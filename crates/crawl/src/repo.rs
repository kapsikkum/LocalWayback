//! Repository access for the crawl tables.
//!
//! Every mutation the crawler needs is here so the service never writes SQL
//! inline. `claim_batch` runs in one `BEGIN IMMEDIATE` transaction: two
//! processes cannot hand the same frontier row to two fetchers.

use sqlx::AnyPool;

use localwayback_core::Result as CoreResult;
use localwayback_core::ids::{new_id, now_ms};

use crate::error::Result;
use crate::model::{
    CrawlCounters, CrawlRun, FrontierEntry, FrontierState, HostState, RunStatus, Seed, SeedKind,
    UrlState,
};
use localwayback_core::db::DbBool;

// ---------------------------------------------------------------- seeds

#[derive(Debug, Clone)]
pub struct SeedInsert {
    pub name: String,
    pub kind: SeedKind,
    pub entry_json: String,
    pub scope_json: String,
    pub schedule_cron: Option<String>,
    pub enabled: bool,
}

#[derive(sqlx::FromRow)]
struct SeedRow {
    id: String,
    name: String,
    kind: String,
    entry_json: String,
    scope_json: String,
    schedule_cron: Option<String>,
    enabled: DbBool,
    paused: DbBool,
    created_at: i64,
    updated_at: i64,
    last_run_at: Option<i64>,
    last_run_id: Option<String>,
}

impl TryFrom<SeedRow> for Seed {
    type Error = crate::CrawlError;

    fn try_from(row: SeedRow) -> Result<Self> {
        Ok(Self {
            id: row.id,
            name: row.name,
            kind: row.kind.parse()?,
            entry_json: row.entry_json,
            scope_json: row.scope_json,
            schedule_cron: row.schedule_cron,
            enabled: *row.enabled,
            paused: *row.paused,
            created_at: row.created_at,
            updated_at: row.updated_at,
            last_run_at: row.last_run_at,
            last_run_id: row.last_run_id,
        })
    }
}

const SEED_COLUMNS: &str = "id, name, kind, entry_json, scope_json, schedule_cron, enabled, \
     paused, created_at, updated_at, last_run_at, last_run_id";

pub async fn insert_seed(pool: &AnyPool, insert: &SeedInsert) -> CoreResult<String> {
    let id = new_id();
    let now = now_ms();
    localwayback_core::db::query(
        "INSERT INTO web_seeds
             (id, name, kind, entry_json, scope_json, schedule_cron, enabled, paused,
              created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, 0, ?, ?)",
    )
    .bind(&id)
    .bind(&insert.name)
    .bind(insert.kind.as_str())
    .bind(&insert.entry_json)
    .bind(&insert.scope_json)
    .bind(&insert.schedule_cron)
    .bind(DbBool(insert.enabled))
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(id)
}

pub async fn get_seed(pool: &AnyPool, id: &str) -> Result<Option<Seed>> {
    let sql = format!("SELECT {SEED_COLUMNS} FROM web_seeds WHERE id = ?");
    let row = localwayback_core::db::query_as::<SeedRow>(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?;
    row.map(Seed::try_from).transpose()
}

pub async fn list_seeds(pool: &AnyPool) -> CoreResult<Vec<Seed>> {
    let sql = format!("SELECT {SEED_COLUMNS} FROM web_seeds ORDER BY created_at ASC, id ASC");
    let rows = localwayback_core::db::query_as::<SeedRow>(&sql)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| Seed::try_from(row).ok())
        .collect())
}

pub async fn set_seed_paused(pool: &AnyPool, id: &str, paused: bool) -> CoreResult<bool> {
    let result = localwayback_core::db::query(
        "UPDATE web_seeds SET paused = ?, updated_at = ? WHERE id = ?",
    )
    .bind(DbBool(paused))
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

pub async fn set_seed_enabled(pool: &AnyPool, id: &str, enabled: bool) -> CoreResult<bool> {
    let result = localwayback_core::db::query(
        "UPDATE web_seeds SET enabled = ?, updated_at = ? WHERE id = ?",
    )
    .bind(DbBool(enabled))
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

pub async fn set_seed_last_run(pool: &AnyPool, id: &str, run_id: &str) -> CoreResult<()> {
    set_seed_last_run_at(pool, id, run_id, now_ms()).await
}

pub async fn set_seed_last_run_at(
    pool: &AnyPool,
    id: &str,
    run_id: &str,
    at: i64,
) -> CoreResult<()> {
    localwayback_core::db::query(
        "UPDATE web_seeds SET last_run_at = ?, last_run_id = ?, updated_at = ? WHERE id = ?",
    )
    .bind(at)
    .bind(run_id)
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Set a seed's schedule, and optionally replace its scope (watch promotion).
pub async fn set_seed_watch(
    pool: &AnyPool,
    id: &str,
    schedule_cron: &str,
    scope_json: Option<&str>,
) -> CoreResult<bool> {
    let result = localwayback_core::db::query(
        "UPDATE web_seeds SET schedule_cron = ?, scope_json = COALESCE(?, scope_json),
             updated_at = ? WHERE id = ?",
    )
    .bind(schedule_cron)
    .bind(scope_json)
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

pub async fn seeds_due(pool: &AnyPool, limit: i64) -> CoreResult<Vec<Seed>> {
    let sql = format!(
        "SELECT {SEED_COLUMNS} FROM web_seeds
         WHERE enabled = 1 AND paused = 0 AND schedule_cron IS NOT NULL
         ORDER BY last_run_at ASC LIMIT ?"
    );
    let rows = localwayback_core::db::query_as::<SeedRow>(&sql)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| Seed::try_from(row).ok())
        .collect())
}

// ---------------------------------------------------------------- runs

#[derive(sqlx::FromRow)]
struct RunRow {
    id: String,
    seed_id: Option<String>,
    job_id: Option<String>,
    status: String,
    started_at: Option<i64>,
    finished_at: Option<i64>,
    counters_json: String,
    stopped_reason: Option<String>,
    dry_run: DbBool,
    created_at: i64,
    updated_at: i64,
}

impl TryFrom<RunRow> for CrawlRun {
    type Error = crate::CrawlError;

    fn try_from(row: RunRow) -> Result<Self> {
        Ok(Self {
            id: row.id,
            seed_id: row.seed_id,
            job_id: row.job_id,
            status: row.status.parse()?,
            started_at: row.started_at,
            finished_at: row.finished_at,
            counters_json: row.counters_json,
            stopped_reason: row.stopped_reason,
            dry_run: *row.dry_run,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

const RUN_COLUMNS: &str = "id, seed_id, job_id, status, started_at, finished_at, counters_json, \
     stopped_reason, dry_run, created_at, updated_at";

pub async fn insert_run(
    pool: &AnyPool,
    seed_id: Option<&str>,
    job_id: Option<&str>,
    dry_run: bool,
) -> CoreResult<String> {
    let id = new_id();
    let now = now_ms();
    localwayback_core::db::query(
        "INSERT INTO crawl_runs
             (id, seed_id, job_id, status, counters_json, dry_run, created_at, updated_at)
         VALUES (?, ?, ?, 'queued', '{}', ?, ?, ?)",
    )
    .bind(&id)
    .bind(seed_id)
    .bind(job_id)
    .bind(DbBool(dry_run))
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(id)
}

pub async fn get_run(pool: &AnyPool, id: &str) -> Result<Option<CrawlRun>> {
    let sql = format!("SELECT {RUN_COLUMNS} FROM crawl_runs WHERE id = ?");
    let row = localwayback_core::db::query_as::<RunRow>(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?;
    row.map(CrawlRun::try_from).transpose()
}

pub async fn list_runs(pool: &AnyPool, limit: i64) -> CoreResult<Vec<CrawlRun>> {
    let sql = format!("SELECT {RUN_COLUMNS} FROM crawl_runs ORDER BY created_at DESC LIMIT ?");
    let rows = localwayback_core::db::query_as::<RunRow>(&sql)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| CrawlRun::try_from(row).ok())
        .collect())
}

pub async fn latest_run_for_seed(pool: &AnyPool, seed_id: &str) -> CoreResult<Option<CrawlRun>> {
    let sql = format!(
        "SELECT {RUN_COLUMNS} FROM crawl_runs WHERE seed_id = ?
         ORDER BY created_at DESC LIMIT 1"
    );
    let row = localwayback_core::db::query_as::<RunRow>(&sql)
        .bind(seed_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.and_then(|row| CrawlRun::try_from(row).ok()))
}

pub async fn active_run_for_seed(pool: &AnyPool, seed_id: &str) -> CoreResult<Option<CrawlRun>> {
    let sql = format!(
        "SELECT {RUN_COLUMNS} FROM crawl_runs
         WHERE seed_id = ? AND status IN ('queued', 'running', 'paused')
         ORDER BY created_at DESC LIMIT 1"
    );
    let row = localwayback_core::db::query_as::<RunRow>(&sql)
        .bind(seed_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.and_then(|row| CrawlRun::try_from(row).ok()))
}

pub async fn active_runs(pool: &AnyPool) -> CoreResult<Vec<CrawlRun>> {
    let sql = format!(
        "SELECT {RUN_COLUMNS} FROM crawl_runs
         WHERE status IN ('queued', 'running') ORDER BY created_at ASC"
    );
    let rows = localwayback_core::db::query_as::<RunRow>(&sql)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| CrawlRun::try_from(row).ok())
        .collect())
}

pub async fn set_run_job(pool: &AnyPool, id: &str, job_id: &str) -> CoreResult<()> {
    localwayback_core::db::query("UPDATE crawl_runs SET job_id = ?, updated_at = ? WHERE id = ?")
        .bind(job_id)
        .bind(now_ms())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn set_run_running(pool: &AnyPool, id: &str) -> CoreResult<()> {
    let now = now_ms();
    localwayback_core::db::query(
        "UPDATE crawl_runs SET status = 'running', started_at = COALESCE(started_at, ?),
             updated_at = ? WHERE id = ? AND status IN ('queued', 'running', 'paused')",
    )
    .bind(now)
    .bind(now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_run_status(
    pool: &AnyPool,
    id: &str,
    status: RunStatus,
    stopped_reason: Option<&str>,
) -> CoreResult<()> {
    let now = now_ms();
    let finished = matches!(
        status,
        RunStatus::Done | RunStatus::Aborted | RunStatus::Failed
    )
    .then_some(now);
    localwayback_core::db::query(
        "UPDATE crawl_runs SET status = ?, stopped_reason = COALESCE(?, stopped_reason),
             finished_at = COALESCE(?, finished_at), updated_at = ?
         WHERE id = ? AND status IN ('queued', 'running', 'paused')",
    )
    .bind(status.as_str())
    .bind(stopped_reason)
    .bind(finished)
    .bind(now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn update_run_counters(
    pool: &AnyPool,
    id: &str,
    counters: &CrawlCounters,
) -> CoreResult<()> {
    let json = serde_json::to_string(counters)?;
    localwayback_core::db::query(
        "UPDATE crawl_runs SET counters_json = ?, updated_at = ? WHERE id = ?",
    )
    .bind(json)
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Fail every run whose background job ended without finishing it (a crash, a
/// job that ran out of retries, a job cancelled on the Jobs page). Such a run
/// would otherwise stay active for ever and block its site. Returns the ids.
pub async fn fail_orphaned_runs(pool: &AnyPool) -> CoreResult<Vec<String>> {
    let rows: Vec<(String, String, Option<String>)> = localwayback_core::db::query_as(
        "SELECT r.id, j.status, j.last_error
         FROM crawl_runs r JOIN jobs j ON j.id = r.job_id
         WHERE r.status IN ('queued', 'running')
           AND j.status IN ('failed', 'dead', 'cancelled')",
    )
    .fetch_all(pool)
    .await?;
    let mut failed = Vec::with_capacity(rows.len());
    for (id, job_status, last_error) in rows {
        if job_status == "cancelled" {
            cancel_run(pool, &id).await?;
        } else {
            fail_run(
                pool,
                &id,
                last_error
                    .as_deref()
                    .unwrap_or("The background job stopped."),
            )
            .await?;
        }
        failed.push(id);
    }
    Ok(failed)
}

/// Mark an active run failed and keep the reason with it.
pub async fn fail_run(pool: &AnyPool, id: &str, error: &str) -> CoreResult<()> {
    if let Ok(Some(run)) = get_run(pool, id).await {
        let mut counters = run.counters();
        counters.error = Some(error.chars().take(500).collect());
        update_run_counters(pool, id, &counters).await?;
    }
    set_run_status(pool, id, RunStatus::Failed, Some("error")).await
}

pub async fn set_seed_scope(pool: &AnyPool, id: &str, scope_json: &str) -> CoreResult<()> {
    localwayback_core::db::query(
        "UPDATE web_seeds SET scope_json = ?, updated_at = ? WHERE id = ?",
    )
    .bind(scope_json)
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Remove a seed. Its runs and everything they captured are kept.
pub async fn delete_seed(pool: &AnyPool, id: &str) -> CoreResult<bool> {
    let result = localwayback_core::db::query("DELETE FROM web_seeds WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() == 1)
}

pub async fn pause_run(pool: &AnyPool, id: &str) -> CoreResult<bool> {
    let result = localwayback_core::db::query(
        "UPDATE crawl_runs SET status = 'paused', updated_at = ?
         WHERE id = ? AND status IN ('queued', 'running')",
    )
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

pub async fn resume_run(pool: &AnyPool, id: &str) -> CoreResult<bool> {
    let result = localwayback_core::db::query(
        "UPDATE crawl_runs SET status = 'queued', updated_at = ?
         WHERE id = ? AND status = 'paused'",
    )
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

pub async fn cancel_run(pool: &AnyPool, id: &str) -> CoreResult<bool> {
    let result = localwayback_core::db::query(
        "UPDATE crawl_runs SET status = 'aborted', stopped_reason = 'cancelled',
             finished_at = ?, updated_at = ?
         WHERE id = ? AND status IN ('queued', 'running', 'paused')",
    )
    .bind(now_ms())
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

// ---------------------------------------------------------------- frontier

#[derive(sqlx::FromRow)]
struct FrontierRow {
    run_id: String,
    url: String,
    url_key: String,
    depth: i64,
    parent_url: Option<String>,
    priority: i64,
    state: String,
    attempts: i64,
    last_error: Option<String>,
    scheduled_at: Option<i64>,
    completed_at: Option<i64>,
}

impl FrontierRow {
    fn into_entry(self) -> Option<FrontierEntry> {
        Some(FrontierEntry {
            run_id: self.run_id,
            url: self.url,
            url_key: self.url_key,
            depth: u32::try_from(self.depth).ok()?,
            parent_url: self.parent_url,
            priority: self.priority,
            state: self.state.parse().ok()?,
            attempts: self.attempts,
            last_error: self.last_error,
            scheduled_at: self.scheduled_at,
            completed_at: self.completed_at,
        })
    }
}

const FRONTIER_COLUMNS: &str = "run_id, url, url_key, depth, parent_url, priority, state, \
     attempts, last_error, scheduled_at, completed_at";

#[derive(Debug, Clone)]
pub struct EnqueueUrl {
    pub url: String,
    pub url_key: String,
    pub depth: u32,
    pub parent_url: Option<String>,
    pub priority: i64,
}

/// Insert one URL. Returns `true` when it was new for this run.
pub async fn enqueue(pool: &AnyPool, run_id: &str, item: &EnqueueUrl) -> CoreResult<bool> {
    let result = localwayback_core::db::query(
        "INSERT INTO crawl_frontier
             (run_id, url, url_key, depth, parent_url, priority, state, attempts, scheduled_at)
         VALUES (?, ?, ?, ?, ?, ?, 'queued', 0, ?)
         ON CONFLICT DO NOTHING",
    )
    .bind(run_id)
    .bind(&item.url)
    .bind(&item.url_key)
    .bind(i64::from(item.depth))
    .bind(&item.parent_url)
    .bind(item.priority)
    .bind(now_ms())
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Insert many URLs in one transaction. Returns the number newly inserted.
pub async fn enqueue_many(pool: &AnyPool, run_id: &str, items: &[EnqueueUrl]) -> CoreResult<u64> {
    if items.is_empty() {
        return Ok(0);
    }
    let now = now_ms();
    let mut tx = localwayback_core::db::begin_write(pool).await?;
    let mut inserted = 0u64;
    for item in items {
        let result = localwayback_core::db::query(
            "INSERT INTO crawl_frontier
                 (run_id, url, url_key, depth, parent_url, priority, state, attempts, scheduled_at)
             VALUES (?, ?, ?, ?, ?, ?, 'queued', 0, ?)
             ON CONFLICT DO NOTHING",
        )
        .bind(run_id)
        .bind(&item.url)
        .bind(&item.url_key)
        .bind(i64::from(item.depth))
        .bind(&item.parent_url)
        .bind(item.priority)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        inserted += result.rows_affected();
    }
    tx.commit().await?;
    Ok(inserted)
}

/// Atomically mark up to `limit` queued rows as inflight and return them.
pub async fn claim_batch(
    pool: &AnyPool,
    run_id: &str,
    limit: usize,
) -> CoreResult<Vec<FrontierEntry>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let now = now_ms();
    let mut tx = localwayback_core::db::begin_write(pool).await?;
    let sql = format!(
        "SELECT {FRONTIER_COLUMNS} FROM crawl_frontier
         WHERE run_id = ? AND state = 'queued'
           AND (scheduled_at IS NULL OR scheduled_at <= ?)
         ORDER BY priority DESC, depth ASC, scheduled_at ASC, url_key ASC
         LIMIT ?"
    );
    let rows = localwayback_core::db::query_as::<FrontierRow>(&sql)
        .bind(run_id)
        .bind(now)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&mut *tx)
        .await?;

    let mut claimed = Vec::with_capacity(rows.len());
    for row in rows {
        let result = localwayback_core::db::query(
            "UPDATE crawl_frontier SET state = 'inflight', attempts = attempts + 1,
                 scheduled_at = ?
             WHERE run_id = ? AND url_key = ? AND state = 'queued'",
        )
        .bind(now)
        .bind(&row.run_id)
        .bind(&row.url_key)
        .execute(&mut *tx)
        .await?;
        if result.rows_affected() == 1
            && let Some(mut entry) = row.into_entry()
        {
            entry.state = FrontierState::Inflight;
            entry.attempts += 1;
            claimed.push(entry);
        }
    }
    tx.commit().await?;
    Ok(claimed)
}

pub async fn complete(
    pool: &AnyPool,
    run_id: &str,
    url_key: &str,
    state: FrontierState,
    last_error: Option<&str>,
) -> CoreResult<()> {
    localwayback_core::db::query(
        "UPDATE crawl_frontier SET state = ?, last_error = ?, completed_at = ?
         WHERE run_id = ? AND url_key = ?",
    )
    .bind(state.as_str())
    .bind(last_error)
    .bind(now_ms())
    .bind(run_id)
    .bind(url_key)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn requeue(
    pool: &AnyPool,
    run_id: &str,
    url_key: &str,
    last_error: Option<&str>,
    run_after_ms: i64,
) -> CoreResult<()> {
    localwayback_core::db::query(
        "UPDATE crawl_frontier SET state = 'queued', last_error = ?, scheduled_at = ?,
             completed_at = NULL
         WHERE run_id = ? AND url_key = ?",
    )
    .bind(last_error)
    .bind(run_after_ms)
    .bind(run_id)
    .bind(url_key)
    .execute(pool)
    .await?;
    Ok(())
}

/// Leave out every page still waiting in a run that reached its page limit.
/// Parts of pages already captured stay queued.
pub async fn skip_queued_pages(pool: &AnyPool, run_id: &str) -> CoreResult<u64> {
    let result = localwayback_core::db::query(
        "UPDATE crawl_frontier SET state = 'skipped', last_error = 'page_limit', completed_at = ?
         WHERE run_id = ? AND state = 'queued' AND priority < ?",
    )
    .bind(now_ms())
    .bind(run_id)
    .bind(crate::model::ASSET_PRIORITY)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

/// Crash recovery: reset inflight rows to queued. `older_than_ms` is a
/// `scheduled_at` cutoff (epoch millis) or `None` for every inflight row.
pub async fn reset_inflight(
    pool: &AnyPool,
    run_id: Option<&str>,
    older_than_ms: Option<i64>,
) -> CoreResult<u64> {
    let result = match (run_id, older_than_ms) {
        (Some(run_id), Some(cutoff)) => {
            localwayback_core::db::query(
                "UPDATE crawl_frontier SET state = 'queued', scheduled_at = ?
                 WHERE run_id = ? AND state = 'inflight'
                   AND (scheduled_at IS NULL OR scheduled_at < ?)",
            )
            .bind(now_ms())
            .bind(run_id)
            .bind(cutoff)
            .execute(pool)
            .await?
        }
        (Some(run_id), None) => {
            localwayback_core::db::query(
                "UPDATE crawl_frontier SET state = 'queued', scheduled_at = ?
                 WHERE run_id = ? AND state = 'inflight'",
            )
            .bind(now_ms())
            .bind(run_id)
            .execute(pool)
            .await?
        }
        (None, Some(cutoff)) => {
            localwayback_core::db::query(
                "UPDATE crawl_frontier SET state = 'queued', scheduled_at = ?
                 WHERE state = 'inflight' AND (scheduled_at IS NULL OR scheduled_at < ?)",
            )
            .bind(now_ms())
            .bind(cutoff)
            .execute(pool)
            .await?
        }
        (None, None) => {
            localwayback_core::db::query(
                "UPDATE crawl_frontier SET state = 'queued', scheduled_at = ?
                 WHERE state = 'inflight'",
            )
            .bind(now_ms())
            .execute(pool)
            .await?
        }
    };
    Ok(result.rows_affected())
}

pub async fn count_state(pool: &AnyPool, run_id: &str, state: FrontierState) -> CoreResult<i64> {
    let count: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM crawl_frontier WHERE run_id = ? AND state = ?",
    )
    .bind(run_id)
    .bind(state.as_str())
    .fetch_one(pool)
    .await?;
    Ok(count)
}

pub async fn pending_count(pool: &AnyPool, run_id: &str) -> CoreResult<i64> {
    let count: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM crawl_frontier
         WHERE run_id = ? AND state IN ('queued', 'inflight')",
    )
    .bind(run_id)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

/// The latest reason a URL of this run waited, was left out or failed.
pub async fn last_problem(pool: &AnyPool, run_id: &str) -> CoreResult<Option<String>> {
    Ok(localwayback_core::db::query_scalar(
        "SELECT last_error FROM crawl_frontier
         WHERE run_id = ? AND last_error IS NOT NULL
         ORDER BY depth ASC, scheduled_at DESC LIMIT 1",
    )
    .bind(run_id)
    .fetch_optional(pool)
    .await?)
}

pub async fn list_frontier(
    pool: &AnyPool,
    run_id: &str,
    state: Option<FrontierState>,
    limit: i64,
) -> CoreResult<Vec<FrontierEntry>> {
    let sql = match state {
        Some(_) => format!(
            "SELECT {FRONTIER_COLUMNS} FROM crawl_frontier
             WHERE run_id = ? AND state = ? ORDER BY depth ASC, url_key ASC LIMIT ?"
        ),
        None => format!(
            "SELECT {FRONTIER_COLUMNS} FROM crawl_frontier
             WHERE run_id = ? ORDER BY depth ASC, url_key ASC LIMIT ?"
        ),
    };
    let mut query = localwayback_core::db::query_as::<FrontierRow>(&sql).bind(run_id);
    if let Some(state) = state {
        query = query.bind(state.as_str());
    }
    let rows = query.bind(limit).fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .filter_map(FrontierRow::into_entry)
        .collect())
}

// ---------------------------------------------------------------- hosts

#[derive(sqlx::FromRow)]
struct HostRow {
    host: String,
    robots_json: Option<String>,
    robots_etag: Option<String>,
    robots_fetched_at: Option<i64>,
    robots_status: Option<String>,
    robots_sitemaps_json: Option<String>,
    crawl_delay_ms: Option<i64>,
    last_contact_at: Option<i64>,
    consecutive_failures: i64,
    rate_429: i64,
    circuit_open_until: Option<i64>,
    blocklisted: DbBool,
    bytes_today: i64,
    day_key: Option<String>,
}

impl From<HostRow> for HostState {
    fn from(row: HostRow) -> Self {
        Self {
            host: row.host,
            robots_json: row.robots_json,
            robots_etag: row.robots_etag,
            robots_fetched_at: row.robots_fetched_at,
            robots_status: row.robots_status,
            robots_sitemaps_json: row.robots_sitemaps_json,
            crawl_delay_ms: row.crawl_delay_ms,
            last_contact_at: row.last_contact_at,
            consecutive_failures: row.consecutive_failures,
            rate_429: row.rate_429,
            circuit_open_until: row.circuit_open_until,
            blocklisted: *row.blocklisted,
            bytes_today: row.bytes_today,
            day_key: row.day_key,
        }
    }
}

const HOST_COLUMNS: &str = "host, robots_json, robots_etag, robots_fetched_at, robots_status, \
     robots_sitemaps_json, crawl_delay_ms, last_contact_at, consecutive_failures, rate_429, \
     circuit_open_until, blocklisted, bytes_today, day_key";

pub async fn get_host(pool: &AnyPool, host: &str) -> CoreResult<Option<HostState>> {
    let sql = format!("SELECT {HOST_COLUMNS} FROM crawl_hosts WHERE host = ?");
    let row = localwayback_core::db::query_as::<HostRow>(&sql)
        .bind(host)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(HostState::from))
}

pub async fn list_hosts(pool: &AnyPool, limit: i64) -> CoreResult<Vec<HostState>> {
    let sql = format!("SELECT {HOST_COLUMNS} FROM crawl_hosts ORDER BY host ASC LIMIT ?");
    let rows = localwayback_core::db::query_as::<HostRow>(&sql)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(HostState::from).collect())
}

#[allow(clippy::too_many_arguments)]
pub async fn upsert_robots(
    pool: &AnyPool,
    host: &str,
    robots_json: &str,
    etag: Option<&str>,
    status: &str,
    sitemaps_json: Option<&str>,
    crawl_delay_ms: Option<i64>,
    fetched_at: i64,
) -> CoreResult<()> {
    localwayback_core::db::query(
        "INSERT INTO crawl_hosts
             (host, robots_json, robots_etag, robots_fetched_at, robots_status,
              robots_sitemaps_json, crawl_delay_ms)
         VALUES (?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(host) DO UPDATE SET
             robots_json = excluded.robots_json,
             robots_etag = excluded.robots_etag,
             robots_fetched_at = excluded.robots_fetched_at,
             robots_status = excluded.robots_status,
             robots_sitemaps_json = excluded.robots_sitemaps_json,
             crawl_delay_ms = excluded.crawl_delay_ms",
    )
    .bind(host)
    .bind(robots_json)
    .bind(etag)
    .bind(fetched_at)
    .bind(status)
    .bind(sitemaps_json)
    .bind(crawl_delay_ms)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn touch_host(pool: &AnyPool, host: &str, at: i64) -> CoreResult<()> {
    localwayback_core::db::query(
        "INSERT INTO crawl_hosts (host, last_contact_at) VALUES (?, ?)
         ON CONFLICT(host) DO UPDATE SET last_contact_at = excluded.last_contact_at",
    )
    .bind(host)
    .bind(at)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn record_host_success(pool: &AnyPool, host: &str) -> CoreResult<()> {
    localwayback_core::db::query(
        "INSERT INTO crawl_hosts (host, consecutive_failures, rate_429, circuit_open_until)
         VALUES (?, 0, 0, NULL)
         ON CONFLICT(host) DO UPDATE SET consecutive_failures = 0, rate_429 = 0,
             circuit_open_until = NULL",
    )
    .bind(host)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn record_host_failure(
    pool: &AnyPool,
    host: &str,
    circuit_open_until: Option<i64>,
) -> CoreResult<()> {
    localwayback_core::db::query(
        "INSERT INTO crawl_hosts (host, consecutive_failures, circuit_open_until)
         VALUES (?, 1, ?)
         ON CONFLICT(host) DO UPDATE SET
             consecutive_failures = crawl_hosts.consecutive_failures + 1,
             circuit_open_until = COALESCE(excluded.circuit_open_until,
                                           crawl_hosts.circuit_open_until)",
    )
    .bind(host)
    .bind(circuit_open_until)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn record_host_429(
    pool: &AnyPool,
    host: &str,
    circuit_open_until: Option<i64>,
) -> CoreResult<()> {
    localwayback_core::db::query(
        "INSERT INTO crawl_hosts (host, rate_429, circuit_open_until) VALUES (?, 1, ?)
         ON CONFLICT(host) DO UPDATE SET
             rate_429 = crawl_hosts.rate_429 + 1,
             circuit_open_until = COALESCE(excluded.circuit_open_until,
                                           crawl_hosts.circuit_open_until)",
    )
    .bind(host)
    .bind(circuit_open_until)
    .execute(pool)
    .await?;
    Ok(())
}

/// Add bytes to the host's UTC-day budget and return the new total.
pub async fn add_host_bytes(
    pool: &AnyPool,
    host: &str,
    bytes: i64,
    day_key: &str,
) -> CoreResult<i64> {
    localwayback_core::db::query(
        "INSERT INTO crawl_hosts (host, bytes_today, day_key) VALUES (?, ?, ?)
         ON CONFLICT(host) DO UPDATE SET
             bytes_today = CASE WHEN crawl_hosts.day_key = excluded.day_key
                                THEN crawl_hosts.bytes_today + excluded.bytes_today
                                ELSE excluded.bytes_today END,
             day_key = excluded.day_key",
    )
    .bind(host)
    .bind(bytes)
    .bind(day_key)
    .execute(pool)
    .await?;
    let total: i64 =
        localwayback_core::db::query_scalar("SELECT bytes_today FROM crawl_hosts WHERE host = ?")
            .bind(host)
            .fetch_one(pool)
            .await?;
    Ok(total)
}

pub async fn set_host_blocklisted(pool: &AnyPool, host: &str, blocked: bool) -> CoreResult<()> {
    localwayback_core::db::query(
        "INSERT INTO crawl_hosts (host, blocklisted) VALUES (?, ?)
         ON CONFLICT(host) DO UPDATE SET blocklisted = excluded.blocklisted",
    )
    .bind(host)
    .bind(DbBool(blocked))
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn hosts_with_stale_robots(
    pool: &AnyPool,
    cutoff_ms: i64,
    limit: i64,
) -> CoreResult<Vec<String>> {
    let rows: Vec<(String,)> = localwayback_core::db::query_as(
        "SELECT host FROM crawl_hosts
         WHERE robots_fetched_at IS NULL OR robots_fetched_at < ?
         ORDER BY robots_fetched_at ASC LIMIT ?",
    )
    .bind(cutoff_ms)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(host,)| host).collect())
}

// ---------------------------------------------------------------- url state

#[derive(sqlx::FromRow)]
struct UrlStateRow {
    url_key: String,
    host: Option<String>,
    last_status: Option<i64>,
    last_capture_ts: Option<String>,
    last_etag: Option<String>,
    last_modified: Option<String>,
    content_digest: Option<String>,
    last_record_id: Option<String>,
    times_seen: i64,
    query_variants: i64,
    last_seen_at: Option<i64>,
}

impl From<UrlStateRow> for UrlState {
    fn from(row: UrlStateRow) -> Self {
        Self {
            url_key: row.url_key,
            host: row.host,
            last_status: row.last_status,
            last_capture_ts: row.last_capture_ts,
            last_etag: row.last_etag,
            last_modified: row.last_modified,
            content_digest: row.content_digest,
            last_record_id: row.last_record_id,
            times_seen: row.times_seen,
            query_variants: row.query_variants,
            last_seen_at: row.last_seen_at,
        }
    }
}

const URL_STATE_COLUMNS: &str = "url_key, host, last_status, last_capture_ts, last_etag, \
     last_modified, content_digest, last_record_id, times_seen, query_variants, last_seen_at";

pub async fn get_url_state(pool: &AnyPool, url_key: &str) -> CoreResult<Option<UrlState>> {
    let sql = format!("SELECT {URL_STATE_COLUMNS} FROM crawl_url_state WHERE url_key = ?");
    let row = localwayback_core::db::query_as::<UrlStateRow>(&sql)
        .bind(url_key)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(UrlState::from))
}

pub async fn touch_url_state(pool: &AnyPool, url_key: &str, host: &str) -> CoreResult<()> {
    localwayback_core::db::query(
        "INSERT INTO crawl_url_state (url_key, host, times_seen, last_seen_at)
         VALUES (?, ?, 1, ?)
         ON CONFLICT(url_key) DO UPDATE SET
             host = excluded.host,
             times_seen = crawl_url_state.times_seen + 1,
             last_seen_at = excluded.last_seen_at",
    )
    .bind(url_key)
    .bind(host)
    .bind(now_ms())
    .execute(pool)
    .await?;
    Ok(())
}

/// How many different query strings of one path this run already holds.
/// `variant_prefix` is the URL key up to and including the `?`.
pub async fn count_query_variants(
    pool: &AnyPool,
    run_id: &str,
    variant_prefix: &str,
) -> CoreResult<i64> {
    let length = i64::try_from(variant_prefix.chars().count()).unwrap_or(i64::MAX);
    let count: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM crawl_frontier WHERE run_id = ? AND substr(url_key, 1, ?) = ?",
    )
    .bind(run_id)
    .bind(length)
    .bind(variant_prefix)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

#[allow(clippy::too_many_arguments)]
pub async fn record_capture_state(
    pool: &AnyPool,
    url_key: &str,
    host: &str,
    status: i64,
    timestamp_14: &str,
    etag: Option<&str>,
    last_modified: Option<&str>,
    digest: Option<&str>,
    record_id: Option<&str>,
) -> CoreResult<()> {
    localwayback_core::db::query(
        "INSERT INTO crawl_url_state
             (url_key, host, last_status, last_capture_ts, last_etag, last_modified,
              content_digest, last_record_id, times_seen, last_seen_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 1, ?)
         ON CONFLICT(url_key) DO UPDATE SET
             host = excluded.host,
             last_status = excluded.last_status,
             last_capture_ts = excluded.last_capture_ts,
             last_etag = COALESCE(excluded.last_etag, crawl_url_state.last_etag),
             last_modified = COALESCE(excluded.last_modified, crawl_url_state.last_modified),
             content_digest = COALESCE(excluded.content_digest, crawl_url_state.content_digest),
             last_record_id = COALESCE(excluded.last_record_id, crawl_url_state.last_record_id),
             times_seen = crawl_url_state.times_seen + 1,
             last_seen_at = excluded.last_seen_at",
    )
    .bind(url_key)
    .bind(host)
    .bind(status)
    .bind(timestamp_14)
    .bind(etag)
    .bind(last_modified)
    .bind(digest)
    .bind(record_id)
    .bind(now_ms())
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn record_revisit_state(
    pool: &AnyPool,
    url_key: &str,
    status: i64,
    timestamp_14: &str,
) -> CoreResult<()> {
    localwayback_core::db::query(
        "UPDATE crawl_url_state SET last_status = ?, last_capture_ts = ?, last_seen_at = ?,
             times_seen = times_seen + 1
         WHERE url_key = ?",
    )
    .bind(status)
    .bind(timestamp_14)
    .bind(now_ms())
    .bind(url_key)
    .execute(pool)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------- redirects

pub async fn insert_redirect(
    pool: &AnyPool,
    run_id: &str,
    from_url_key: &str,
    to_url: &str,
    status: i64,
    ordinal: i64,
) -> CoreResult<()> {
    localwayback_core::db::query(
        "INSERT INTO crawl_redirects
             (run_id, from_url_key, to_url, status, ordinal, created_at)
         VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT (run_id, from_url_key, ordinal) DO UPDATE SET
             to_url = excluded.to_url,
             status = excluded.status,
             created_at = excluded.created_at",
    )
    .bind(run_id)
    .bind(from_url_key)
    .bind(to_url)
    .bind(status)
    .bind(ordinal)
    .bind(now_ms())
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn list_redirects(
    pool: &AnyPool,
    run_id: &str,
    limit: i64,
) -> CoreResult<Vec<(String, String, i64, i64)>> {
    let rows: Vec<(String, String, i64, i64)> = localwayback_core::db::query_as(
        "SELECT from_url_key, to_url, status, ordinal FROM crawl_redirects
         WHERE run_id = ? ORDER BY from_url_key ASC, ordinal ASC LIMIT ?",
    )
    .bind(run_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use localwayback_core::config::DatabaseConfig;
    use localwayback_core::db;

    async fn pool() -> (tempfile::TempDir, AnyPool) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("crawl.db");
        let pool = db::connect(&DatabaseConfig {
            url: format!("sqlite://{}", path.display()),
            max_connections: 2,
        })
        .await
        .expect("connect");
        db::migrate(&pool).await.expect("migrate");
        (dir, pool)
    }

    fn url(index: usize) -> EnqueueUrl {
        EnqueueUrl {
            url: format!("https://example.org/p{index}"),
            url_key: format!("org,example)/p{index}"),
            depth: 1,
            parent_url: Some("https://example.org/".to_string()),
            priority: 0,
        }
    }

    #[tokio::test]
    async fn frontier_resumes_after_a_simulated_crash() {
        let (_dir, pool) = pool().await;
        let run = insert_run(&pool, None, None, false).await.expect("run");
        enqueue_many(&pool, &run, &[url(1), url(2), url(3)])
            .await
            .expect("enqueue");
        let first = claim_batch(&pool, &run, 2).await.expect("claim");
        assert_eq!(first.len(), 2);
        assert_eq!(
            count_state(&pool, &run, FrontierState::Inflight)
                .await
                .unwrap(),
            2
        );

        // Simulate a process kill: nothing completed, the next startup resets
        // inflight rows and the run resumes at the URL, not the beginning.
        let reset = reset_inflight(&pool, Some(&run), None)
            .await
            .expect("reset");
        assert_eq!(reset, 2);
        assert_eq!(
            count_state(&pool, &run, FrontierState::Queued)
                .await
                .unwrap(),
            3
        );

        let second = claim_batch(&pool, &run, 50).await.expect("claim");
        assert_eq!(second.len(), 3);
        let keys: std::collections::HashSet<&str> =
            second.iter().map(|entry| entry.url_key.as_str()).collect();
        assert!(keys.contains("org,example)/p1"));
        assert!(keys.contains("org,example)/p3"));
    }

    #[tokio::test]
    async fn claim_is_idempotent_for_a_url_key() {
        let (_dir, pool) = pool().await;
        let run = insert_run(&pool, None, None, false).await.expect("run");
        assert!(enqueue(&pool, &run, &url(1)).await.expect("enqueue"));
        assert!(!enqueue(&pool, &run, &url(1)).await.expect("duplicate"));
        complete(&pool, &run, "org,example)/p1", FrontierState::Done, None)
            .await
            .expect("complete");
        assert_eq!(
            count_state(&pool, &run, FrontierState::Done).await.unwrap(),
            1
        );
    }
}
