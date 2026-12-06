//! Quarantine records for objects that cannot be adopted or trusted.

use serde::Serialize;
use sqlx::AnyPool;

use crate::error::Result;
use crate::ids::new_id;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct QuarantineRecord {
    pub id: String,
    pub tier: String,
    pub backend_key: String,
    pub quarantine_key: String,
    pub reason: String,
    pub size_bytes: Option<i64>,
    pub created_at: i64,
    pub resolved_at: Option<i64>,
    pub action: Option<String>,
}

const QUARANTINE_COLUMNS: &str = "id, tier, backend_key, quarantine_key, reason, size_bytes,
     created_at, resolved_at, action";

#[allow(clippy::too_many_arguments)]
pub async fn insert(
    pool: &AnyPool,
    tier: &str,
    backend_key: &str,
    quarantine_key: &str,
    reason: &str,
    size_bytes: Option<u64>,
    now: i64,
) -> Result<String> {
    let id = new_id();
    crate::db::query(
        "INSERT INTO quarantine
             (id, tier, backend_key, quarantine_key, reason, size_bytes, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(tier)
    .bind(backend_key)
    .bind(quarantine_key)
    .bind(reason)
    .bind(size_bytes.and_then(|v| i64::try_from(v).ok()))
    .bind(now)
    .execute(pool)
    .await?;
    Ok(id)
}

pub async fn open(pool: &AnyPool, limit: i64) -> Result<Vec<QuarantineRecord>> {
    let sql = format!(
        "SELECT {QUARANTINE_COLUMNS} FROM quarantine
         WHERE resolved_at IS NULL ORDER BY created_at ASC LIMIT ?"
    );
    let rows = crate::db::query_as::<QuarantineRecord>(&sql)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn count_open(pool: &AnyPool) -> Result<i64> {
    let count: i64 =
        crate::db::query_scalar("SELECT COUNT(*) FROM quarantine WHERE resolved_at IS NULL")
            .fetch_one(pool)
            .await?;
    Ok(count)
}

pub async fn get(pool: &AnyPool, id: &str) -> Result<Option<QuarantineRecord>> {
    let sql = format!("SELECT {QUARANTINE_COLUMNS} FROM quarantine WHERE id = ?");
    let row = crate::db::query_as::<QuarantineRecord>(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

/// Close a quarantine entry. `action` is `adopt` or `purge`.
pub async fn resolve(pool: &AnyPool, id: &str, action: &str, now: i64) -> Result<bool> {
    let result = crate::db::query(
        "UPDATE quarantine SET resolved_at = ?, action = ?
         WHERE id = ? AND resolved_at IS NULL",
    )
    .bind(now)
    .bind(action)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}
