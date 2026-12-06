//! Persistence for DHT nodes, observations, rollups, runs and blocklist.

use localwayback_core::ids::{new_id, now_ms};
use serde::Serialize;
use sqlx::AnyPool;

use crate::error::Result;
use localwayback_core::db::DbBool;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct DhtNodeRecord {
    pub id: String,
    pub addr: String,
    pub last_seen_at: i64,
    pub failures: i64,
    pub responded: DbBool,
    pub routing_bucket: i64,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct DiscoveryRecord {
    pub info_hash: String,
    pub first_seen_at: i64,
    pub last_seen_at: i64,
    pub observations: i64,
    pub metadata_state: String,
    pub attempts: i64,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct DhtRunRecord {
    pub id: String,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub counters_json: Option<String>,
    pub stopped_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct BlocklistRecord {
    pub sha1_hex: String,
    pub reason: Option<String>,
    pub added_at: i64,
    pub source: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct DhtSummary {
    pub nodes: i64,
    pub stale_nodes: i64,
    pub discoveries: i64,
    pub pending: i64,
    pub fetched: i64,
    pub failed: i64,
    pub blocked: i64,
    pub skipped: i64,
    pub observations: i64,
    pub blocklist: i64,
    pub queue_depth: i64,
    pub last_run_at: Option<i64>,
}

pub async fn ensure_node_id(pool: &AnyPool) -> Result<String> {
    let candidate = crate::dht::codec::random_id_hex();
    localwayback_core::db::query(
        "INSERT INTO schema_meta (key, value) VALUES ('dht_node_id', ?)
         ON CONFLICT (key) DO NOTHING",
    )
    .bind(&candidate)
    .execute(pool)
    .await?;
    let id: String = localwayback_core::db::query_scalar(
        "SELECT value FROM schema_meta WHERE key = 'dht_node_id'",
    )
    .fetch_one(pool)
    .await?;
    Ok(id)
}

pub async fn node(pool: &AnyPool, id: &str) -> Result<Option<DhtNodeRecord>> {
    let row = localwayback_core::db::query_as::<DhtNodeRecord>(
        "SELECT id, addr, last_seen_at, failures, responded, routing_bucket
         FROM dht_nodes WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn node_by_addr(pool: &AnyPool, addr: &str) -> Result<Option<DhtNodeRecord>> {
    let row = localwayback_core::db::query_as::<DhtNodeRecord>(
        "SELECT id, addr, last_seen_at, failures, responded, routing_bucket
         FROM dht_nodes WHERE addr = ? LIMIT 1",
    )
    .bind(addr)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Insert a node, updating it when already known. When its bucket is full the
/// worst node (most failures, then oldest) is evicted.
pub async fn store_node(
    pool: &AnyPool,
    id: &str,
    addr: &str,
    bucket: i64,
    bucket_size: usize,
    now: i64,
) -> Result<()> {
    if let Some(existing) = node(pool, id).await? {
        localwayback_core::db::query(
            "UPDATE dht_nodes SET addr = ?, last_seen_at = ?, responded = 1,
                    failures = 0, routing_bucket = ?
             WHERE id = ?",
        )
        .bind(addr)
        .bind(now)
        .bind(bucket)
        .bind(&existing.id)
        .execute(pool)
        .await?;
        return Ok(());
    }
    let count: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM dht_nodes WHERE routing_bucket = ?",
    )
    .bind(bucket)
    .fetch_one(pool)
    .await?;
    if count >= i64::try_from(bucket_size.max(1)).unwrap_or(1) {
        let worst: Option<String> = localwayback_core::db::query_scalar(
            "SELECT id FROM dht_nodes WHERE routing_bucket = ?
             ORDER BY failures DESC, last_seen_at ASC LIMIT 1",
        )
        .bind(bucket)
        .fetch_optional(pool)
        .await?;
        if let Some(worst) = worst {
            localwayback_core::db::query("DELETE FROM dht_nodes WHERE id = ?")
                .bind(worst)
                .execute(pool)
                .await?;
        }
    }
    localwayback_core::db::query(
        "INSERT INTO dht_nodes (id, addr, last_seen_at, failures, responded, routing_bucket)
         VALUES (?, ?, ?, 0, 1, ?)
         ON CONFLICT (id) DO UPDATE SET addr = excluded.addr,
             last_seen_at = excluded.last_seen_at, failures = 0, responded = 1",
    )
    .bind(id)
    .bind(addr)
    .bind(now)
    .bind(bucket)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn mark_node_failure(pool: &AnyPool, id: &str, now: i64) -> Result<()> {
    localwayback_core::db::query(
        "UPDATE dht_nodes SET failures = failures + 1, responded = 0, last_seen_at = ?
         WHERE id = ?",
    )
    .bind(now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn delete_node(pool: &AnyPool, id: &str) -> Result<()> {
    localwayback_core::db::query("DELETE FROM dht_nodes WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn refresh_candidates(
    pool: &AnyPool,
    stale_before: i64,
    limit: i64,
) -> Result<Vec<DhtNodeRecord>> {
    let rows = localwayback_core::db::query_as::<DhtNodeRecord>(
        "SELECT id, addr, last_seen_at, failures, responded, routing_bucket
         FROM dht_nodes
         WHERE failures < 5 AND last_seen_at <= ?
         ORDER BY failures ASC, last_seen_at ASC LIMIT ?",
    )
    .bind(stale_before)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn random_nodes(pool: &AnyPool, limit: i64) -> Result<Vec<DhtNodeRecord>> {
    let rows = localwayback_core::db::query_as::<DhtNodeRecord>(
        "SELECT id, addr, last_seen_at, failures, responded, routing_bucket
         FROM dht_nodes WHERE failures < 5 ORDER BY RANDOM() LIMIT ?",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn record_observation(
    pool: &AnyPool,
    info_hash: &str,
    node_id: &str,
    addr: &str,
    kind: &str,
    seen_at: i64,
) -> Result<bool> {
    if !valid_sha1(info_hash) {
        return Ok(false);
    }
    let result = localwayback_core::db::query(
        "INSERT INTO dht_observations (info_hash, node_id, addr, kind, seen_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT DO NOTHING",
    )
    .bind(info_hash)
    .bind(node_id)
    .bind(addr)
    .bind(kind)
    .bind(seen_at)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

pub async fn rollup_discoveries(pool: &AnyPool) -> Result<()> {
    localwayback_core::db::query(
        "INSERT INTO dht_discoveries
             (info_hash, first_seen_at, last_seen_at, observations, metadata_state, attempts, last_error)
         SELECT info_hash, MIN(seen_at), MAX(seen_at), COUNT(*), 'pending', 0, NULL
         FROM dht_observations WHERE 1 = 1 GROUP BY info_hash
         ON CONFLICT (info_hash) DO UPDATE SET
             last_seen_at = CASE
                 WHEN excluded.last_seen_at > dht_discoveries.last_seen_at
                 THEN excluded.last_seen_at ELSE dht_discoveries.last_seen_at END,
             observations = (
                 SELECT COUNT(*) FROM dht_observations o
                 WHERE o.info_hash = excluded.info_hash
             ),
             metadata_state = CASE
                 WHEN dht_discoveries.metadata_state = 'failed'
                      AND excluded.last_seen_at > dht_discoveries.last_seen_at
                 THEN 'pending' ELSE dht_discoveries.metadata_state END,
             attempts = CASE
                 WHEN dht_discoveries.metadata_state = 'failed'
                      AND excluded.last_seen_at > dht_discoveries.last_seen_at
                 THEN 0 ELSE dht_discoveries.attempts END",
    )
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn prune_observations(pool: &AnyPool, before: i64) -> Result<u64> {
    let result = localwayback_core::db::query("DELETE FROM dht_observations WHERE seen_at < ?")
        .bind(before)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

pub async fn discoveries_due(
    pool: &AnyPool,
    limit: i64,
    max_attempts: i64,
) -> Result<Vec<DiscoveryRecord>> {
    let rows = localwayback_core::db::query_as::<DiscoveryRecord>(
        "SELECT info_hash, first_seen_at, last_seen_at, observations,
                metadata_state, attempts, last_error
         FROM dht_discoveries
         WHERE metadata_state = 'pending' AND attempts < ?
         ORDER BY first_seen_at ASC LIMIT ?",
    )
    .bind(max_attempts)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn peers_for_discovery(
    pool: &AnyPool,
    info_hash: &str,
    limit: i64,
) -> Result<Vec<String>> {
    let rows: Vec<String> = localwayback_core::db::query_scalar(
        "SELECT addr FROM dht_observations
         WHERE info_hash = ? AND addr <> ''
         GROUP BY addr ORDER BY MAX(seen_at) DESC LIMIT ?",
    )
    .bind(info_hash)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn set_discovery_state(
    pool: &AnyPool,
    info_hash: &str,
    state: &str,
    error: Option<&str>,
) -> Result<()> {
    localwayback_core::db::query(
        "UPDATE dht_discoveries SET metadata_state = ?, last_error = ? WHERE info_hash = ?",
    )
    .bind(state)
    .bind(error)
    .bind(info_hash)
    .execute(pool)
    .await?;
    Ok(())
}

/// Count a failed whole-fetch attempt. It becomes `failed` at the configured
/// ceiling; a later observation rollup can move it back to `pending`.
pub async fn record_attempt_failure(
    pool: &AnyPool,
    info_hash: &str,
    error: &str,
    max_attempts: i64,
) -> Result<String> {
    localwayback_core::db::query(
        "UPDATE dht_discoveries
         SET attempts = attempts + 1, last_error = ?,
             metadata_state = CASE WHEN attempts + 1 >= ? THEN 'failed' ELSE 'pending' END
         WHERE info_hash = ?",
    )
    .bind(error)
    .bind(max_attempts)
    .bind(info_hash)
    .execute(pool)
    .await?;
    let state: Option<String> = localwayback_core::db::query_scalar(
        "SELECT metadata_state FROM dht_discoveries WHERE info_hash = ?",
    )
    .bind(info_hash)
    .fetch_optional(pool)
    .await?;
    Ok(state.unwrap_or_else(|| "failed".to_string()))
}

pub async fn blocklist_contains(pool: &AnyPool, sha1_hex: &str) -> Result<bool> {
    let found: Option<i64> =
        localwayback_core::db::query_scalar("SELECT 1 FROM dht_blocklist WHERE sha1_hex = ?")
            .bind(sha1_hex)
            .fetch_optional(pool)
            .await?;
    Ok(found.is_some())
}

pub async fn add_blocklist(
    pool: &AnyPool,
    sha1_hex: &str,
    reason: Option<&str>,
    source: Option<&str>,
) -> Result<bool> {
    if !valid_sha1(sha1_hex) {
        return Ok(false);
    }
    let result = localwayback_core::db::query(
        "INSERT INTO dht_blocklist (sha1_hex, reason, added_at, source)
         VALUES (?, ?, ?, ?)
         ON CONFLICT (sha1_hex) DO UPDATE SET
             reason = COALESCE(excluded.reason, dht_blocklist.reason),
             source = COALESCE(excluded.source, dht_blocklist.source)",
    )
    .bind(sha1_hex.to_ascii_lowercase())
    .bind(reason)
    .bind(now_ms())
    .bind(source)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn remove_blocklist(pool: &AnyPool, sha1_hex: &str) -> Result<bool> {
    let result = localwayback_core::db::query("DELETE FROM dht_blocklist WHERE sha1_hex = ?")
        .bind(sha1_hex)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() == 1)
}

pub async fn blocklist(pool: &AnyPool, limit: i64) -> Result<Vec<BlocklistRecord>> {
    let rows = localwayback_core::db::query_as::<BlocklistRecord>(
        "SELECT sha1_hex, reason, added_at, source FROM dht_blocklist
         ORDER BY added_at DESC LIMIT ?",
    )
    .bind(limit.clamp(1, 10_000))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn start_run(pool: &AnyPool, counters: &serde_json::Value) -> Result<String> {
    let id = new_id();
    localwayback_core::db::query(
        "INSERT INTO dht_runs (id, started_at, counters_json) VALUES (?, ?, ?)",
    )
    .bind(&id)
    .bind(now_ms())
    .bind(counters.to_string())
    .execute(pool)
    .await?;
    Ok(id)
}

pub async fn finish_run(
    pool: &AnyPool,
    id: &str,
    counters: &serde_json::Value,
    stopped_reason: Option<&str>,
) -> Result<()> {
    localwayback_core::db::query(
        "UPDATE dht_runs SET finished_at = ?, counters_json = ?, stopped_reason = ?
         WHERE id = ?",
    )
    .bind(now_ms())
    .bind(counters.to_string())
    .bind(stopped_reason)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn recent_runs(pool: &AnyPool, limit: i64) -> Result<Vec<DhtRunRecord>> {
    let rows = localwayback_core::db::query_as::<DhtRunRecord>(
        "SELECT id, started_at, finished_at, counters_json, stopped_reason
         FROM dht_runs ORDER BY started_at DESC LIMIT ?",
    )
    .bind(limit.clamp(1, 100))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn new_discoveries_since(pool: &AnyPool, since: i64) -> Result<i64> {
    let count: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM dht_discoveries WHERE first_seen_at >= ?",
    )
    .bind(since)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

pub async fn summary(pool: &AnyPool) -> Result<DhtSummary> {
    let nodes: i64 = localwayback_core::db::query_scalar("SELECT COUNT(*) FROM dht_nodes")
        .fetch_one(pool)
        .await?;
    let stale_nodes: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM dht_nodes WHERE last_seen_at < ?",
    )
    .bind(now_ms() - 900_000)
    .fetch_one(pool)
    .await?;
    let discoveries: i64 =
        localwayback_core::db::query_scalar("SELECT COUNT(*) FROM dht_discoveries")
            .fetch_one(pool)
            .await?;
    let pending: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM dht_discoveries WHERE metadata_state = 'pending'",
    )
    .fetch_one(pool)
    .await?;
    let fetched: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM dht_discoveries WHERE metadata_state = 'fetched'",
    )
    .fetch_one(pool)
    .await?;
    let failed: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM dht_discoveries WHERE metadata_state = 'failed'",
    )
    .fetch_one(pool)
    .await?;
    let blocked: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM dht_discoveries WHERE metadata_state = 'blocked'",
    )
    .fetch_one(pool)
    .await?;
    let skipped: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM dht_discoveries WHERE metadata_state = 'skipped'",
    )
    .fetch_one(pool)
    .await?;
    let observations: i64 =
        localwayback_core::db::query_scalar("SELECT COUNT(*) FROM dht_observations")
            .fetch_one(pool)
            .await?;
    let blocklist: i64 = localwayback_core::db::query_scalar("SELECT COUNT(*) FROM dht_blocklist")
        .fetch_one(pool)
        .await?;
    let queue_depth: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM jobs WHERE kind IN ('dht_crawl', 'dht_metadata_fetch')
         AND status IN ('queued', 'running')",
    )
    .fetch_one(pool)
    .await?;
    let last_run_at: Option<i64> =
        localwayback_core::db::query_scalar("SELECT MAX(started_at) FROM dht_runs")
            .fetch_one(pool)
            .await?;
    Ok(DhtSummary {
        nodes,
        stale_nodes,
        discoveries,
        pending,
        fetched,
        failed,
        blocked,
        skipped,
        observations,
        blocklist,
        queue_depth,
        last_run_at,
    })
}

pub async fn kind_paused(pool: &AnyPool, kind: &str) -> Result<bool> {
    let paused: Option<i64> = localwayback_core::db::query_scalar(
        "SELECT 1 FROM job_kind_config WHERE kind = ? AND concurrency = 0",
    )
    .bind(kind)
    .fetch_optional(pool)
    .await?;
    Ok(paused.is_some())
}

pub async fn set_kind_paused(pool: &AnyPool, kind: &str, paused: bool) -> Result<()> {
    localwayback_core::db::query(
        "INSERT INTO job_kind_config (kind, concurrency, updated_at) VALUES (?, ?, ?)
         ON CONFLICT (kind) DO UPDATE SET concurrency = excluded.concurrency,
             updated_at = excluded.updated_at",
    )
    .bind(kind)
    .bind(if paused { 0 } else { 1 })
    .bind(now_ms())
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn cancel_queued(pool: &AnyPool, kinds: &[&str]) -> Result<u64> {
    if kinds.is_empty() {
        return Ok(0);
    }
    let placeholders = std::iter::repeat_n("?", kinds.len())
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "UPDATE jobs SET status = 'cancelled', updated_at = ?,
         last_error = 'torrent/DHT paused by operator'
         WHERE status = 'queued' AND kind IN ({placeholders})"
    );
    let mut query = localwayback_core::db::query(&sql).bind(now_ms());
    for kind in kinds {
        query = query.bind(*kind);
    }
    let result = query.execute(pool).await?;
    Ok(result.rows_affected())
}

pub async fn active_jobs(pool: &AnyPool, kind: &str, except_id: Option<&str>) -> Result<i64> {
    let count: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM jobs WHERE kind = ? AND status IN ('queued', 'running')
         AND (? IS NULL OR id <> ?)",
    )
    .bind(kind)
    .bind(except_id)
    .bind(except_id)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

fn valid_sha1(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}
