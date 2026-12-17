//! Resumable upload sessions.

use serde::Serialize;
use sqlx::AnyPool;

use crate::error::{CoreError, Result};
use crate::ids::now_ms;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct UploadRecord {
    pub id: String,
    pub user_id: Option<String>,
    pub filename: String,
    pub filename_raw: Option<String>,
    pub claimed_mime: Option<String>,
    pub size_hint: Option<i64>,
    pub received_bytes: i64,
    pub chunk_size: i64,
    pub temp_path: String,
    pub collection_id: Option<String>,
    pub tags_json: Option<String>,
    pub state: String,
    pub error: Option<String>,
    pub item_id: Option<String>,
    pub warc_job_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub expires_at: i64,
}

const UPLOAD_COLUMNS: &str = "id, user_id, filename, filename_raw, claimed_mime, size_hint,
     received_bytes, chunk_size, temp_path, collection_id, tags_json, state, error,
     item_id, warc_job_id, created_at, updated_at, expires_at";

#[derive(Debug, Clone)]
pub struct NewUpload {
    /// Server-generated ULID. Temp paths are derived from this, never from user input.
    pub id: String,
    /// Owning user. `None` for the auth-disabled operator or system callers;
    /// such sessions are only reachable by admins.
    pub user_id: Option<String>,
    /// Sanitised display name; never used as a path component.
    pub filename: String,
    /// Original name, capped before storage. Metadata only.
    pub filename_raw: Option<String>,
    pub claimed_mime: Option<String>,
    pub size_hint: Option<u64>,
    pub chunk_size: u64,
    /// Absolute path inside `<data_dir>/tmp/uploads`.
    pub temp_path: String,
    pub collection_id: Option<String>,
    pub tags_json: Option<String>,
    pub expires_at: i64,
}

pub async fn create(pool: &AnyPool, upload: &NewUpload) -> Result<String> {
    let now = now_ms();
    crate::db::query(
        "INSERT INTO uploads
             (id, user_id, filename, filename_raw, claimed_mime, size_hint, received_bytes,
              chunk_size, temp_path, collection_id, tags_json, state, created_at,
              updated_at, expires_at)
         VALUES (?, ?, ?, ?, ?, ?, 0, ?, ?, ?, ?, 'open', ?, ?, ?)",
    )
    .bind(&upload.id)
    .bind(upload.user_id.as_deref())
    .bind(&upload.filename)
    .bind(upload.filename_raw.as_deref())
    .bind(upload.claimed_mime.as_deref())
    .bind(upload.size_hint.and_then(|v| i64::try_from(v).ok()))
    .bind(i64::try_from(upload.chunk_size).unwrap_or(i64::MAX))
    .bind(&upload.temp_path)
    .bind(upload.collection_id.as_deref())
    .bind(upload.tags_json.as_deref())
    .bind(now)
    .bind(now)
    .bind(upload.expires_at)
    .execute(pool)
    .await?;
    Ok(upload.id.clone())
}

pub async fn get(pool: &AnyPool, id: &str) -> Result<Option<UploadRecord>> {
    let sql = format!("SELECT {UPLOAD_COLUMNS} FROM uploads WHERE id = ?");
    let row = crate::db::query_as::<UploadRecord>(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

/// Ids of the last WARC indexing job for an upload.
pub async fn warc_job_id(pool: &AnyPool, id: &str) -> Result<Option<String>> {
    let job: Option<Option<String>> =
        crate::db::query_scalar("SELECT warc_job_id FROM uploads WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    Ok(job.flatten())
}

/// Compare-and-set the received byte offset. Returns false when another writer
/// already advanced it (or the session is no longer open).
pub async fn advance_received(
    pool: &AnyPool,
    id: &str,
    expected: i64,
    new_received: i64,
) -> Result<bool> {
    let result = crate::db::query(
        "UPDATE uploads SET received_bytes = ?, updated_at = ?
         WHERE id = ? AND state = 'open' AND received_bytes = ?",
    )
    .bind(new_received)
    .bind(now_ms())
    .bind(id)
    .bind(expected)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

pub async fn set_size_hint(pool: &AnyPool, id: &str, size_hint: u64) -> Result<()> {
    crate::db::query(
        "UPDATE uploads SET size_hint = ?, updated_at = ?
         WHERE id = ? AND size_hint IS NULL AND state = 'open'",
    )
    .bind(i64::try_from(size_hint).unwrap_or(i64::MAX))
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Attach an already-created upload to the authenticated caller. The bind is
/// deliberately separate so the existing upload tests and CLI paths keep their
/// current shape; quota enforcement reads this column at completion.
pub async fn set_user_id(pool: &AnyPool, id: &str, user_id: &str) -> Result<()> {
    crate::db::query("UPDATE uploads SET user_id = ?, updated_at = ? WHERE id = ?")
        .bind(user_id)
        .bind(now_ms())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Atomically move a session from one state to another.
pub async fn transition(pool: &AnyPool, id: &str, from: &str, to: &str) -> Result<bool> {
    let result =
        crate::db::query("UPDATE uploads SET state = ?, updated_at = ? WHERE id = ? AND state = ?")
            .bind(to)
            .bind(now_ms())
            .bind(id)
            .bind(from)
            .execute(pool)
            .await?;
    Ok(result.rows_affected() == 1)
}

pub async fn mark_complete(pool: &AnyPool, id: &str, item_id: &str) -> Result<()> {
    crate::db::query(
        "UPDATE uploads SET state = 'complete', item_id = ?, error = NULL, updated_at = ?
         WHERE id = ? AND state = 'completing'",
    )
    .bind(item_id)
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Put a failed completion back into `open` so the client can retry.
pub async fn release_completing(pool: &AnyPool, id: &str, error: &str) -> Result<()> {
    crate::db::query(
        "UPDATE uploads SET state = 'open', error = ?, updated_at = ?
         WHERE id = ? AND state = 'completing'",
    )
    .bind(error)
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn mark_aborted(pool: &AnyPool, id: &str) -> Result<bool> {
    transition(pool, id, "open", "aborted").await
}

pub async fn mark_expired(pool: &AnyPool, id: &str) -> Result<bool> {
    let result = crate::db::query(
        "UPDATE uploads SET state = 'expired', updated_at = ?
         WHERE id = ? AND state = 'open'",
    )
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Sessions whose expiry has passed and which are still open.
pub async fn stale(pool: &AnyPool, now: i64, limit: i64) -> Result<Vec<UploadRecord>> {
    let sql = format!(
        "SELECT {UPLOAD_COLUMNS} FROM uploads
         WHERE state = 'open' AND expires_at < ?
         ORDER BY expires_at ASC LIMIT ?"
    );
    let rows = crate::db::query_as::<UploadRecord>(&sql)
        .bind(now)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Unfinished, unexpired sessions a user currently holds.
pub async fn count_open_for_user(pool: &AnyPool, user_id: &str, now: i64) -> Result<i64> {
    let count: i64 = crate::db::query_scalar(
        "SELECT COUNT(*) FROM uploads
         WHERE user_id = ? AND state IN ('open', 'completing') AND expires_at >= ?",
    )
    .bind(user_id)
    .bind(now)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

/// Bytes charged to a user's quota: the declared (else received) size of open
/// sessions plus the final size of completed ones. `exclude` skips one session
/// so completion can re-check without counting itself twice.
pub async fn quota_bytes_for_user(
    pool: &AnyPool,
    user_id: &str,
    now: i64,
    exclude: Option<&str>,
) -> Result<i64> {
    let sum: i64 = crate::db::query_scalar(
        "SELECT CAST(COALESCE(SUM(
             CASE WHEN state = 'complete' THEN received_bytes
                  WHEN COALESCE(size_hint, 0) > received_bytes
                  THEN COALESCE(size_hint, 0) ELSE received_bytes END
         ), 0) AS BIGINT)
         FROM uploads
         WHERE user_id = ?
           AND id <> ?
           AND (state = 'complete'
                OR (state IN ('open', 'completing') AND expires_at >= ?))",
    )
    .bind(user_id)
    .bind(exclude.unwrap_or(""))
    .bind(now)
    .fetch_one(pool)
    .await?;
    Ok(sum)
}

pub async fn count_by_state(pool: &AnyPool) -> Result<Vec<(String, i64)>> {
    let rows: Vec<(String, i64)> =
        crate::db::query_as("SELECT state, COUNT(*) FROM uploads GROUP BY state ORDER BY state")
            .fetch_all(pool)
            .await?;
    Ok(rows)
}

/// Validate a chunk's `Content-Range` bounds against session state.
pub fn check_chunk(
    received: i64,
    start: u64,
    end_inclusive: u64,
    total: Option<u64>,
    max_upload_bytes: u64,
    size_hint: Option<u64>,
) -> Result<()> {
    let received = u64::try_from(received).unwrap_or(u64::MAX);
    if start != received {
        return Err(CoreError::Conflict(format!(
            "chunk starts at {start}, expected {received} (contiguous chunks only)"
        )));
    }
    if end_inclusive < start {
        return Err(CoreError::InvalidInput(
            "Content-Range end is before start".to_string(),
        ));
    }
    let end_exclusive = end_inclusive
        .checked_add(1)
        .ok_or_else(|| CoreError::InvalidInput("Content-Range end overflows".to_string()))?;
    if end_exclusive > max_upload_bytes {
        return Err(CoreError::InvalidInput(format!(
            "chunk would exceed the {max_upload_bytes}-byte upload limit"
        )));
    }
    if let Some(hint) = size_hint
        && end_exclusive > hint
    {
        return Err(CoreError::InvalidInput(format!(
            "chunk end {end_exclusive} exceeds the session size hint {hint}"
        )));
    }
    if let Some(total) = total {
        if total > max_upload_bytes {
            return Err(CoreError::InvalidInput(format!(
                "declared total {total} exceeds the {max_upload_bytes}-byte upload limit"
            )));
        }
        if end_exclusive > total {
            return Err(CoreError::InvalidInput(format!(
                "chunk end {end_exclusive} exceeds declared total {total}"
            )));
        }
        if let Some(hint) = size_hint
            && hint != total
        {
            return Err(CoreError::Conflict(format!(
                "declared total {total} does not match the session size hint {hint}"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contiguous_chunks_only() {
        assert!(check_chunk(0, 0, 99, Some(100), 1_000, Some(100)).is_ok());
        assert!(check_chunk(0, 10, 19, Some(100), 1_000, Some(100)).is_err());
        assert!(check_chunk(100, 100, 199, Some(200), 1_000, Some(200)).is_ok());
    }

    #[test]
    fn caps_and_totals_are_enforced() {
        assert!(check_chunk(0, 0, 99, Some(1_001), 1_000, None).is_err());
        assert!(check_chunk(0, 0, 99, Some(200), 1_000, Some(100)).is_err());
        assert!(check_chunk(0, 0, 99, Some(50), 1_000, None).is_err());
        assert!(check_chunk(0, 9, 0, Some(10), 1_000, None).is_err());
    }
}
