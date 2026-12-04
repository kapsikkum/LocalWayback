//! Bookkeeping for export requests and finished artifacts.

use localwayback_core::ids::{new_id, now_ms};
use serde::Serialize;
use sqlx::SqlitePool;

use crate::error::Result;
use crate::scope::{ExportFormat, ExportScope, state};

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ExportRecord {
    pub id: String,
    pub scope_kind: String,
    pub scope_id: Option<String>,
    pub scope_label: String,
    pub format: String,
    pub state: String,
    pub path: Option<String>,
    pub bytes: i64,
    pub item_count: i64,
    pub artifact_sha256: Option<String>,
    pub progress_json: Option<String>,
    pub error: Option<String>,
    pub job_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub finished_at: Option<i64>,
}

const COLUMNS: &str = "id, scope_kind, scope_id, scope_label, format, state, path,
     bytes, item_count, artifact_sha256, progress_json, error, job_id,
     created_at, updated_at, finished_at";

/// Insert a queued export and return its id.
pub async fn create(
    pool: &SqlitePool,
    scope: &ExportScope,
    scope_label: &str,
    format: ExportFormat,
) -> Result<String> {
    let id = new_id();
    let now = now_ms();
    sqlx::query(
        "INSERT INTO exports
             (id, scope_kind, scope_id, scope_label, format, state,
              bytes, item_count, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, 0, 0, ?, ?)",
    )
    .bind(&id)
    .bind(scope.kind())
    .bind(scope.id())
    .bind(scope_label)
    .bind(format.as_str())
    .bind(state::QUEUED)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(id)
}

pub async fn get(pool: &SqlitePool, id: &str) -> Result<Option<ExportRecord>> {
    let sql = format!("SELECT {COLUMNS} FROM exports WHERE id = ?");
    let row = sqlx::query_as::<_, ExportRecord>(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

pub async fn list_recent(pool: &SqlitePool, limit: i64) -> Result<Vec<ExportRecord>> {
    let sql = format!("SELECT {COLUMNS} FROM exports ORDER BY created_at DESC, id DESC LIMIT ?");
    let rows = sqlx::query_as::<_, ExportRecord>(&sql)
        .bind(limit.clamp(1, 200))
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn set_job(pool: &SqlitePool, id: &str, job_id: &str) -> Result<()> {
    sqlx::query("UPDATE exports SET job_id = ?, updated_at = ? WHERE id = ?")
        .bind(job_id)
        .bind(now_ms())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn mark_running(pool: &SqlitePool, id: &str) -> Result<()> {
    sqlx::query(
        "UPDATE exports SET state = ?, error = NULL, updated_at = ?
         WHERE id = ? AND state IN ('queued', 'running')",
    )
    .bind(state::RUNNING)
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_progress(pool: &SqlitePool, id: &str, progress: &serde_json::Value) -> Result<()> {
    let json = serde_json::to_string(progress)?;
    sqlx::query(
        "UPDATE exports SET progress_json = ?, updated_at = ?
         WHERE id = ? AND state = 'running'",
    )
    .bind(json)
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn finish_success(
    pool: &SqlitePool,
    id: &str,
    path: &str,
    bytes: u64,
    items: u64,
    artifact_sha256: &str,
) -> Result<()> {
    let now = now_ms();
    let bytes = i64::try_from(bytes).unwrap_or(i64::MAX);
    let items = i64::try_from(items).unwrap_or(i64::MAX);
    sqlx::query(
        "UPDATE exports SET
             state = 'succeeded', path = ?, bytes = ?, item_count = ?,
             artifact_sha256 = ?, error = NULL, finished_at = ?, updated_at = ?
         WHERE id = ?",
    )
    .bind(path)
    .bind(bytes)
    .bind(items)
    .bind(artifact_sha256)
    .bind(now)
    .bind(now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn finish_failure(
    pool: &SqlitePool,
    id: &str,
    error: &str,
    cancelled: bool,
) -> Result<()> {
    let now = now_ms();
    let state = if cancelled {
        state::CANCELLED
    } else {
        state::FAILED
    };
    sqlx::query(
        "UPDATE exports SET state = ?, path = NULL, error = ?, finished_at = ?, updated_at = ?
         WHERE id = ?",
    )
    .bind(state)
    .bind(error)
    .bind(now)
    .bind(now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Delete bookkeeping for an export (used when enqueueing fails).
pub async fn delete(pool: &SqlitePool, id: &str) -> Result<()> {
    sqlx::query("DELETE FROM exports WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}
