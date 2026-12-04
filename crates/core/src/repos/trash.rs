//! Trash retention for evicted replicas.

use serde::Serialize;
use sqlx::SqlitePool;

use crate::error::Result;
use crate::ids::new_id;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct TrashRecord {
    pub id: String,
    pub blob_hash: String,
    pub tier: String,
    pub backend_key: String,
    pub trash_key: String,
    pub size_bytes: Option<i64>,
    pub trashed_at: i64,
    pub expires_at: i64,
    pub purged_at: Option<i64>,
    pub last_error: Option<String>,
}

const TRASH_COLUMNS: &str = "id, blob_hash, tier, backend_key, trash_key, size_bytes,
     trashed_at, expires_at, purged_at, last_error";

#[allow(clippy::too_many_arguments)]
pub async fn insert(
    pool: &SqlitePool,
    blob_hash: &str,
    tier: &str,
    backend_key: &str,
    trash_key: &str,
    size_bytes: Option<u64>,
    now: i64,
    expires_at: i64,
) -> Result<String> {
    let id = new_id();
    sqlx::query(
        "INSERT INTO trash
             (id, blob_hash, tier, backend_key, trash_key, size_bytes, trashed_at, expires_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(blob_hash)
    .bind(tier)
    .bind(backend_key)
    .bind(trash_key)
    .bind(size_bytes.and_then(|v| i64::try_from(v).ok()))
    .bind(now)
    .bind(expires_at)
    .execute(pool)
    .await?;
    Ok(id)
}

pub async fn expired(pool: &SqlitePool, now: i64, limit: i64) -> Result<Vec<TrashRecord>> {
    let sql = format!(
        "SELECT {TRASH_COLUMNS} FROM trash
         WHERE purged_at IS NULL AND expires_at <= ?
         ORDER BY expires_at ASC LIMIT ?"
    );
    let rows = sqlx::query_as::<_, TrashRecord>(&sql)
        .bind(now)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn mark_purged(pool: &SqlitePool, id: &str, now: i64, error: Option<&str>) -> Result<()> {
    if error.is_some() {
        sqlx::query("UPDATE trash SET last_error = ? WHERE id = ?")
            .bind(error)
            .bind(id)
            .execute(pool)
            .await?;
    } else {
        sqlx::query("UPDATE trash SET purged_at = ?, last_error = NULL WHERE id = ?")
            .bind(now)
            .bind(id)
            .execute(pool)
            .await?;
    }
    Ok(())
}

pub async fn pending_for_blob(pool: &SqlitePool, blob_hash: &str) -> Result<i64> {
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM trash WHERE blob_hash = ? AND purged_at IS NULL")
            .bind(blob_hash)
            .fetch_one(pool)
            .await?;
    Ok(count)
}

pub async fn pending_count(pool: &SqlitePool) -> Result<i64> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM trash WHERE purged_at IS NULL")
        .fetch_one(pool)
        .await?;
    Ok(count)
}
