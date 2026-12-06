//! Taken-down content hashes that ingest must refuse.
//!
//! A takedown tombstones the items that point at a blob, but the same bytes
//! could be uploaded again and would create a fresh live item. A row here makes
//! ingest fail for that BLAKE3 until an admin removes it.

use serde::Serialize;
use sqlx::{AnyConnection, AnyPool};

use crate::error::Result;
use crate::ids::now_ms;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct BlockedBlob {
    pub blake3_hex: String,
    pub reason: String,
    pub takedown_id: Option<String>,
    pub blocked_by: String,
    pub blocked_at: i64,
}

/// Record a blocked hash inside the caller's transaction. Re-blocking keeps the
/// original row so the first reason and actor survive.
pub async fn block_tx(
    conn: &mut AnyConnection,
    blake3_hex: &str,
    reason: &str,
    takedown_id: Option<&str>,
    blocked_by: &str,
) -> Result<()> {
    crate::db::query(
        "INSERT INTO blocked_blobs
             (blake3_hex, reason, takedown_id, blocked_by, blocked_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT DO NOTHING",
    )
    .bind(blake3_hex)
    .bind(reason)
    .bind(takedown_id)
    .bind(blocked_by)
    .bind(now_ms())
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn is_blocked(pool: &AnyPool, blake3_hex: &str) -> Result<bool> {
    let found: Option<i64> =
        crate::db::query_scalar("SELECT 1 FROM blocked_blobs WHERE blake3_hex = ?")
            .bind(blake3_hex)
            .fetch_optional(pool)
            .await?;
    Ok(found.is_some())
}

pub async fn list(pool: &AnyPool, limit: i64) -> Result<Vec<BlockedBlob>> {
    let rows = crate::db::query_as::<BlockedBlob>(
        "SELECT blake3_hex, reason, takedown_id, blocked_by, blocked_at
         FROM blocked_blobs
         ORDER BY blocked_at DESC, blake3_hex ASC
         LIMIT ?",
    )
    .bind(limit.clamp(1, 500))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Remove a hash from the blocklist. Returns false when it was not blocked.
pub async fn unblock(pool: &AnyPool, blake3_hex: &str) -> Result<bool> {
    let result = crate::db::query("DELETE FROM blocked_blobs WHERE blake3_hex = ?")
        .bind(blake3_hex)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}
