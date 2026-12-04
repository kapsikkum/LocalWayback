//! Storage tier registry.

use sqlx::SqlitePool;

use crate::config::TierConfig;
use crate::error::Result;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct TierRecord {
    pub name: String,
    pub backend_type: String,
    pub role: String,
    pub priority: i64,
    pub writable: bool,
    pub readable: bool,
    pub high_watermark_pct: Option<i64>,
    pub low_watermark_pct: Option<i64>,
    pub max_bytes: Option<i64>,
    pub config_json: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Insert a tier or update its mutable configuration.
///
/// The `config_json` stored here is the redacted form from
/// [`TierConfig::public_config_json`]; credentials never reach the database.
pub async fn upsert(pool: &SqlitePool, tier: &TierConfig, now: i64) -> Result<()> {
    sqlx::query(
        "INSERT INTO storage_tiers
             (name, backend_type, role, priority, writable, readable,
              high_watermark_pct, low_watermark_pct, max_bytes, config_json,
              created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (name) DO UPDATE SET
             backend_type = excluded.backend_type,
             role = excluded.role,
             priority = excluded.priority,
             writable = excluded.writable,
             readable = excluded.readable,
             high_watermark_pct = excluded.high_watermark_pct,
             low_watermark_pct = excluded.low_watermark_pct,
             max_bytes = excluded.max_bytes,
             config_json = excluded.config_json,
             updated_at = excluded.updated_at",
    )
    .bind(&tier.name)
    .bind(&tier.backend)
    .bind(&tier.role)
    .bind(tier.priority)
    .bind(tier.writable)
    .bind(tier.readable)
    .bind(tier.high_watermark_pct.map(i64::from))
    .bind(tier.low_watermark_pct.map(i64::from))
    .bind(tier.max_bytes.and_then(|v| i64::try_from(v).ok()))
    .bind(tier.public_config_json())
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn get(pool: &SqlitePool, name: &str) -> Result<Option<TierRecord>> {
    let row = sqlx::query_as::<_, TierRecord>(
        "SELECT name, backend_type, role, priority, writable, readable,
                high_watermark_pct, low_watermark_pct, max_bytes, config_json,
                created_at, updated_at
         FROM storage_tiers WHERE name = ?",
    )
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn list(pool: &SqlitePool) -> Result<Vec<TierRecord>> {
    let rows = sqlx::query_as::<_, TierRecord>(
        "SELECT name, backend_type, role, priority, writable, readable,
                high_watermark_pct, low_watermark_pct, max_bytes, config_json,
                created_at, updated_at
         FROM storage_tiers ORDER BY priority ASC, name ASC",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Remove tier rows that no longer appear in config.
pub async fn delete_missing(pool: &SqlitePool, keep: &[String]) -> Result<u64> {
    // `storage_tiers` is referenced by replicas; keep the statement simple and
    // let foreign keys protect data. Callers should only prune empty tiers.
    let mut removed = 0;
    for row in list(pool).await? {
        if !keep.iter().any(|name| name == &row.name) {
            let result = sqlx::query("DELETE FROM storage_tiers WHERE name = ?")
                .bind(&row.name)
                .execute(pool)
                .await;
            if result.is_ok() {
                removed += 1;
            }
        }
    }
    Ok(removed)
}
