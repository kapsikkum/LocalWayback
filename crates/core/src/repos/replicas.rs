//! Per-tier blob replicas and the read/eviction queries built on them.

use sqlx::{AnyConnection, AnyPool};

use serde::Serialize;

use crate::db::DbBool;
use crate::domain::ReplicaState;
use crate::error::Result;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ReplicaRecord {
    pub blob_hash: String,
    pub tier: String,
    pub backend_key: String,
    pub state: String,
    pub verified_at: Option<i64>,
    pub checksum_ok: Option<DbBool>,
    pub error_count: i64,
    pub last_error: Option<String>,
    pub bytes_on_disk: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// A replica that may serve a read, ordered by tier priority.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ReadCandidate {
    pub blob_hash: String,
    pub tier: String,
    pub backend_key: String,
    pub priority: i64,
    pub verified_at: Option<i64>,
}

/// A replica eligible for watermark eviction.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct EvictionCandidate {
    pub blob_hash: String,
    pub backend_key: String,
    pub size_bytes: i64,
}

/// A replica plus the expected digests, for integrity scans.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct VerifyCandidate {
    pub blob_hash: String,
    pub tier: String,
    pub backend_key: String,
    pub expected_size: i64,
}

pub async fn upsert_present(
    pool: &AnyPool,
    blob_hash: &str,
    tier: &str,
    backend_key: &str,
    bytes_on_disk: u64,
    now: i64,
) -> Result<()> {
    let mut conn = pool.acquire().await?;
    upsert_present_tx(&mut conn, blob_hash, tier, backend_key, bytes_on_disk, now).await
}

pub async fn upsert_present_tx(
    conn: &mut AnyConnection,
    blob_hash: &str,
    tier: &str,
    backend_key: &str,
    bytes_on_disk: u64,
    now: i64,
) -> Result<()> {
    crate::db::query(
        "INSERT INTO blob_replicas
             (blob_hash, tier, backend_key, state, verified_at, checksum_ok,
              error_count, last_error, bytes_on_disk, created_at, updated_at)
         VALUES (?, ?, ?, 'present', ?, 1, 0, NULL, ?, ?, ?)
         ON CONFLICT (blob_hash, tier) DO UPDATE SET
             backend_key = excluded.backend_key,
             state = 'present',
             verified_at = excluded.verified_at,
             checksum_ok = 1,
             error_count = 0,
             last_error = NULL,
             bytes_on_disk = excluded.bytes_on_disk,
             updated_at = excluded.updated_at",
    )
    .bind(blob_hash)
    .bind(tier)
    .bind(backend_key)
    .bind(now)
    .bind(i64::try_from(bytes_on_disk).unwrap_or(i64::MAX))
    .bind(now)
    .bind(now)
    .execute(conn)
    .await?;
    Ok(())
}

/// Move a replica to a new state. Corrupt/missing transitions increment the
/// error counter; recovery to `present` clears it.
pub async fn set_state(
    pool: &AnyPool,
    blob_hash: &str,
    tier: &str,
    state: ReplicaState,
    error: Option<&str>,
    now: i64,
) -> Result<()> {
    let counts_as_error = matches!(state, ReplicaState::Corrupt | ReplicaState::Missing);
    if state == ReplicaState::Present {
        crate::db::query(
            "UPDATE blob_replicas
             SET state = ?, last_error = NULL, error_count = 0,
                 verified_at = ?, updated_at = ?
             WHERE blob_hash = ? AND tier = ?",
        )
        .bind(state.as_str())
        .bind(now)
        .bind(now)
        .bind(blob_hash)
        .bind(tier)
        .execute(pool)
        .await?;
    } else {
        crate::db::query(
            "UPDATE blob_replicas
             SET state = ?, last_error = ?,
                 error_count = error_count + ?,
                 bytes_on_disk = CASE WHEN ? = 'missing' THEN NULL ELSE bytes_on_disk END,
                 updated_at = ?
             WHERE blob_hash = ? AND tier = ?",
        )
        .bind(state.as_str())
        .bind(error)
        .bind(i64::from(counts_as_error))
        .bind(state.as_str())
        .bind(now)
        .bind(blob_hash)
        .bind(tier)
        .execute(pool)
        .await?;
    }
    Ok(())
}

pub async fn mark_verified(
    pool: &AnyPool,
    blob_hash: &str,
    tier: &str,
    checksum_ok: bool,
    now: i64,
) -> Result<()> {
    let state = if checksum_ok {
        ReplicaState::Present
    } else {
        ReplicaState::Corrupt
    };
    crate::db::query(
        "UPDATE blob_replicas
         SET state = ?, checksum_ok = ?, verified_at = ?,
             error_count = CASE WHEN ? THEN 0 ELSE error_count + 1 END,
             last_error = CASE WHEN ? THEN NULL ELSE 'checksum mismatch' END,
             updated_at = ?
         WHERE blob_hash = ? AND tier = ?",
    )
    .bind(state.as_str())
    .bind(DbBool(checksum_ok))
    .bind(now)
    .bind(DbBool(checksum_ok))
    .bind(DbBool(checksum_ok))
    .bind(now)
    .bind(blob_hash)
    .bind(tier)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn get(pool: &AnyPool, blob_hash: &str, tier: &str) -> Result<Option<ReplicaRecord>> {
    let row = crate::db::query_as::<ReplicaRecord>(
        "SELECT blob_hash, tier, backend_key, state, verified_at, checksum_ok,
                error_count, last_error, bytes_on_disk, created_at, updated_at
         FROM blob_replicas WHERE blob_hash = ? AND tier = ?",
    )
    .bind(blob_hash)
    .bind(tier)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Present, readable replicas ordered by tier priority then freshness.
pub async fn read_candidates(pool: &AnyPool, blob_hash: &str) -> Result<Vec<ReadCandidate>> {
    let rows = crate::db::query_as::<ReadCandidate>(
        "SELECT r.blob_hash, r.tier, r.backend_key, t.priority, r.verified_at
         FROM blob_replicas r
         JOIN storage_tiers t ON t.name = r.tier
         WHERE r.blob_hash = ? AND r.state = 'present' AND t.readable = 1
         ORDER BY t.priority ASC,
                  CASE WHEN r.verified_at IS NULL THEN 1 ELSE 0 END ASC,
                  r.verified_at DESC",
    )
    .bind(blob_hash)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Every replica row for a blob, ordered by tier priority.
pub async fn list_for_blob(pool: &AnyPool, blob_hash: &str) -> Result<Vec<ReplicaRecord>> {
    let rows = crate::db::query_as::<ReplicaRecord>(
        "SELECT r.blob_hash, r.tier, r.backend_key, r.state, r.verified_at, r.checksum_ok,
                r.error_count, r.last_error, r.bytes_on_disk, r.created_at, r.updated_at
         FROM blob_replicas r
         JOIN storage_tiers t ON t.name = r.tier
         WHERE r.blob_hash = ?
         ORDER BY t.priority ASC, r.tier ASC",
    )
    .bind(blob_hash)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Present replica count on one tier.
pub async fn tier_present_count(pool: &AnyPool, tier: &str) -> Result<i64> {
    let count: i64 = crate::db::query_scalar(
        "SELECT COUNT(*) FROM blob_replicas WHERE tier = ? AND state = 'present'",
    )
    .bind(tier)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

pub async fn present_count(pool: &AnyPool, blob_hash: &str) -> Result<i64> {
    let count: i64 = crate::db::query_scalar(
        "SELECT COUNT(*) FROM blob_replicas WHERE blob_hash = ? AND state = 'present'",
    )
    .bind(blob_hash)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

/// Bytes currently consumed by present replicas on a tier.
pub async fn tier_used_bytes(pool: &AnyPool, tier: &str) -> Result<i64> {
    let total: Option<i64> = crate::db::query_scalar(
        "SELECT CAST(COALESCE(SUM(COALESCE(bytes_on_disk, 0)), 0) AS BIGINT) FROM blob_replicas
         WHERE tier = ? AND state = 'present'",
    )
    .bind(tier)
    .fetch_one(pool)
    .await?;
    Ok(total.unwrap_or(0))
}

/// Unpinned blobs with at least one other present replica, oldest access first.
pub async fn eviction_candidates(
    pool: &AnyPool,
    tier: &str,
    limit: i64,
) -> Result<Vec<EvictionCandidate>> {
    let rows = crate::db::query_as::<EvictionCandidate>(
        "SELECT r.blob_hash, r.backend_key,
                COALESCE(r.bytes_on_disk, b.size_bytes) AS size_bytes
         FROM blob_replicas r
         JOIN blobs b ON b.blake3_hex = r.blob_hash
         WHERE r.tier = ?1
           AND r.state = 'present'
           AND NOT EXISTS (
               SELECT 1 FROM items i
               WHERE i.primary_blob_hash = r.blob_hash
                 AND i.pinned = 1
                 AND i.deleted_at IS NULL
           )
           AND EXISTS (
               SELECT 1 FROM blob_replicas r2
               WHERE r2.blob_hash = r.blob_hash
                 AND r2.state = 'present'
                 AND r2.tier <> r.tier
           )
         ORDER BY COALESCE(b.last_accessed_at, b.created_at) ASC, r.blob_hash ASC
         LIMIT ?2",
    )
    .bind(tier)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn list_for_tier(
    pool: &AnyPool,
    tier: &str,
    state: Option<ReplicaState>,
) -> Result<Vec<ReplicaRecord>> {
    let rows = match state {
        Some(state) => {
            crate::db::query_as::<ReplicaRecord>(
                "SELECT blob_hash, tier, backend_key, state, verified_at, checksum_ok,
                        error_count, last_error, bytes_on_disk, created_at, updated_at
                 FROM blob_replicas WHERE tier = ? AND state = ? ORDER BY blob_hash",
            )
            .bind(tier)
            .bind(state.as_str())
            .fetch_all(pool)
            .await?
        }
        None => {
            crate::db::query_as::<ReplicaRecord>(
                "SELECT blob_hash, tier, backend_key, state, verified_at, checksum_ok,
                        error_count, last_error, bytes_on_disk, created_at, updated_at
                 FROM blob_replicas WHERE tier = ? ORDER BY blob_hash",
            )
            .bind(tier)
            .fetch_all(pool)
            .await?
        }
    };
    Ok(rows)
}

/// Verify candidates (present replicas) limited for a scrub/verify pass.
pub async fn verify_candidates(
    pool: &AnyPool,
    tier: Option<&str>,
    limit: i64,
) -> Result<Vec<VerifyCandidate>> {
    let rows = match tier {
        Some(tier) => {
            crate::db::query_as::<VerifyCandidate>(
                "SELECT r.blob_hash, r.tier, r.backend_key, b.size_bytes AS expected_size
                 FROM blob_replicas r JOIN blobs b ON b.blake3_hex = r.blob_hash
                 WHERE r.tier = ? AND r.state = 'present'
                 ORDER BY COALESCE(r.verified_at, 0) ASC LIMIT ?",
            )
            .bind(tier)
            .bind(limit)
            .fetch_all(pool)
            .await?
        }
        None => {
            crate::db::query_as::<VerifyCandidate>(
                "SELECT r.blob_hash, r.tier, r.backend_key, b.size_bytes AS expected_size
                 FROM blob_replicas r JOIN blobs b ON b.blake3_hex = r.blob_hash
                 WHERE r.state = 'present'
                 ORDER BY COALESCE(r.verified_at, 0) ASC LIMIT ?",
            )
            .bind(limit)
            .fetch_all(pool)
            .await?
        }
    };
    Ok(rows)
}

pub async fn state_counts(pool: &AnyPool) -> Result<Vec<(String, String, i64)>> {
    let rows: Vec<(String, String, i64)> = crate::db::query_as(
        "SELECT tier, state, COUNT(*) FROM blob_replicas GROUP BY tier, state ORDER BY tier, state",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AgeCandidate {
    pub blob_hash: String,
    pub backend_key: String,
    pub size_bytes: i64,
    pub created_at: i64,
}

/// Present replicas older than `cutoff_ms`, for age-based tier migration.
pub async fn present_older_than(
    pool: &AnyPool,
    tier: &str,
    cutoff_ms: i64,
    limit: i64,
) -> Result<Vec<AgeCandidate>> {
    let rows = crate::db::query_as::<AgeCandidate>(
        "SELECT r.blob_hash, r.backend_key, COALESCE(r.bytes_on_disk, b.size_bytes) AS size_bytes,
                b.created_at
         FROM blob_replicas r JOIN blobs b ON b.blake3_hex = r.blob_hash
         WHERE r.tier = ? AND r.state = 'present' AND b.created_at <= ?
         ORDER BY b.created_at ASC, r.blob_hash ASC
         LIMIT ?",
    )
    .bind(tier)
    .bind(cutoff_ms)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}
