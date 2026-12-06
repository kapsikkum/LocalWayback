//! Content-addressed blob metadata.

use sqlx::{AnyConnection, AnyPool};

use serde::Serialize;

use crate::error::Result;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct BlobRecord {
    pub blake3_hex: String,
    pub sha256_hex: String,
    pub size_bytes: i64,
    pub mime: Option<String>,
    pub media_kind: String,
    pub format_id: Option<String>,
    pub created_at: i64,
    pub last_accessed_at: Option<i64>,
    pub refcount_derived: i64,
}

#[derive(Debug, Clone)]
pub struct NewBlob {
    pub blake3_hex: String,
    pub sha256_hex: String,
    pub size_bytes: u64,
    pub mime: Option<String>,
    pub media_kind: String,
    pub format_id: Option<String>,
}

/// Insert or refresh blob metadata.
pub async fn upsert(pool: &AnyPool, blob: &NewBlob, now: i64) -> Result<()> {
    let mut conn = pool.acquire().await?;
    upsert_tx(&mut conn, blob, now).await
}

pub async fn upsert_tx(conn: &mut AnyConnection, blob: &NewBlob, now: i64) -> Result<()> {
    let size = i64::try_from(blob.size_bytes).unwrap_or(i64::MAX);
    crate::db::query(
        "INSERT INTO blobs
             (blake3_hex, sha256_hex, size_bytes, mime, media_kind, format_id,
              created_at, refcount_derived)
         VALUES (?, ?, ?, ?, ?, ?, ?, 0)
         ON CONFLICT (blake3_hex) DO UPDATE SET
             sha256_hex = excluded.sha256_hex,
             size_bytes = excluded.size_bytes,
             mime = COALESCE(excluded.mime, blobs.mime),
             media_kind = excluded.media_kind,
             format_id = COALESCE(excluded.format_id, blobs.format_id)",
    )
    .bind(&blob.blake3_hex)
    .bind(&blob.sha256_hex)
    .bind(size)
    .bind(blob.mime.as_deref())
    .bind(&blob.media_kind)
    .bind(blob.format_id.as_deref())
    .bind(now)
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn get(pool: &AnyPool, blake3_hex: &str) -> Result<Option<BlobRecord>> {
    let row = crate::db::query_as::<BlobRecord>(
        "SELECT blake3_hex, sha256_hex, size_bytes, mime, media_kind, format_id,
                created_at, last_accessed_at, refcount_derived
         FROM blobs WHERE blake3_hex = ?",
    )
    .bind(blake3_hex)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Hashes matching a hex prefix, newest first. At most two are returned so the
/// caller can tell "no match" from "ambiguous prefix".
pub async fn hashes_by_prefix(pool: &AnyPool, prefix: &str) -> Result<Vec<String>> {
    let rows = crate::db::query_scalar(
        "SELECT blake3_hex FROM blobs WHERE blake3_hex LIKE ?
         ORDER BY created_at DESC, blake3_hex ASC LIMIT 2",
    )
    .bind(format!("{prefix}%"))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Record a read access (best effort; does not fail the read path).
pub async fn touch(pool: &AnyPool, blake3_hex: &str, now: i64) -> Result<()> {
    crate::db::query("UPDATE blobs SET last_accessed_at = ? WHERE blake3_hex = ?")
        .bind(now)
        .bind(blake3_hex)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn total_bytes(pool: &AnyPool) -> Result<i64> {
    let total: Option<i64> =
        crate::db::query_scalar("SELECT CAST(COALESCE(SUM(size_bytes), 0) AS BIGINT) FROM blobs")
            .fetch_one(pool)
            .await?;
    Ok(total.unwrap_or(0))
}

pub async fn count(pool: &AnyPool) -> Result<i64> {
    let count: i64 = crate::db::query_scalar("SELECT COUNT(*) FROM blobs")
        .fetch_one(pool)
        .await?;
    Ok(count)
}

/// Hashes that [`delete_unreferenced`] would remove right now.
pub async fn unreferenced_hashes(pool: &AnyPool) -> Result<Vec<String>> {
    let rows: Vec<String> = crate::db::query_scalar(
        "SELECT blake3_hex FROM blobs
         WHERE blake3_hex NOT IN (
                 SELECT primary_blob_hash FROM items WHERE primary_blob_hash IS NOT NULL
             )
           AND blake3_hex NOT IN (SELECT blob_hash FROM parity_shards)
           AND NOT EXISTS (
                 SELECT 1 FROM blob_replicas r
                 WHERE r.blob_hash = blobs.blake3_hex AND r.state = 'present'
             )
           AND NOT EXISTS (
                 SELECT 1 FROM trash t
                 WHERE t.blob_hash = blobs.blake3_hex AND t.purged_at IS NULL
             )",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Delete one unreferenced blob row, returning true when it was removed.
pub async fn delete_if_unreferenced(pool: &AnyPool, blake3_hex: &str) -> Result<bool> {
    let result = crate::db::query(
        "DELETE FROM blobs
         WHERE blake3_hex = ?
           AND blake3_hex NOT IN (
                 SELECT primary_blob_hash FROM items WHERE primary_blob_hash IS NOT NULL
             )
           AND blake3_hex NOT IN (SELECT blob_hash FROM parity_shards)
           AND NOT EXISTS (
                 SELECT 1 FROM blob_replicas r
                 WHERE r.blob_hash = blobs.blake3_hex AND r.state = 'present'
             )
           AND NOT EXISTS (
                 SELECT 1 FROM trash t
                 WHERE t.blob_hash = blobs.blake3_hex AND t.purged_at IS NULL
             )",
    )
    .bind(blake3_hex)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Delete blob rows that no item references and that have no remaining
/// replicas or un-purged trash. Returns the number of blobs removed.
pub async fn delete_unreferenced(pool: &AnyPool) -> Result<u64> {
    let result = crate::db::query(
        "DELETE FROM blobs
         WHERE blake3_hex NOT IN (
                 SELECT primary_blob_hash FROM items WHERE primary_blob_hash IS NOT NULL
             )
           AND blake3_hex NOT IN (SELECT blob_hash FROM parity_shards)
           AND NOT EXISTS (
                 SELECT 1 FROM blob_replicas r
                 WHERE r.blob_hash = blobs.blake3_hex AND r.state = 'present'
             )
           AND NOT EXISTS (
                 SELECT 1 FROM trash t
                 WHERE t.blob_hash = blobs.blake3_hex AND t.purged_at IS NULL
             )",
    )
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}
