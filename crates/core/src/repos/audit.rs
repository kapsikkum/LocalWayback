//! Append-only audit log.

use sqlx::{AnyConnection, AnyPool};

use crate::error::Result;
use crate::ids::{new_id, now_ms};

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AuditRecord {
    pub id: String,
    pub actor: String,
    pub action: String,
    pub target_type: Option<String>,
    pub target_id: Option<String>,
    pub detail_json: Option<String>,
    pub ip: Option<String>,
    pub created_at: i64,
}

/// Append an audit entry. Callers must never include secrets in `detail_json`.
pub async fn append(
    pool: &AnyPool,
    actor: &str,
    action: &str,
    target_type: Option<&str>,
    target_id: Option<&str>,
    detail_json: Option<&str>,
    ip: Option<&str>,
) -> Result<String> {
    let mut conn = pool.acquire().await?;
    append_tx(
        &mut conn,
        actor,
        action,
        target_type,
        target_id,
        detail_json,
        ip,
    )
    .await
}

/// Append an audit entry on an open connection or transaction, so a state
/// change and its audit row commit together.
pub async fn append_tx(
    conn: &mut AnyConnection,
    actor: &str,
    action: &str,
    target_type: Option<&str>,
    target_id: Option<&str>,
    detail_json: Option<&str>,
    ip: Option<&str>,
) -> Result<String> {
    let id = new_id();
    crate::db::query(
        "INSERT INTO audit_log
             (id, actor, action, target_type, target_id, detail_json, ip, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(actor)
    .bind(action)
    .bind(target_type)
    .bind(target_id)
    .bind(detail_json)
    .bind(ip)
    .bind(now_ms())
    .execute(conn)
    .await?;
    Ok(id)
}

pub async fn recent(pool: &AnyPool, limit: i64) -> Result<Vec<AuditRecord>> {
    let rows = crate::db::query_as::<AuditRecord>(
        "SELECT id, actor, action, target_type, target_id, detail_json, ip, created_at
         FROM audit_log ORDER BY created_at DESC, id DESC LIMIT ?",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Latest audit row for one target and action, if any.
pub async fn latest_for_target_action(
    pool: &AnyPool,
    target_type: &str,
    target_id: &str,
    action: &str,
) -> Result<Option<AuditRecord>> {
    let row = crate::db::query_as::<AuditRecord>(
        "SELECT id, actor, action, target_type, target_id, detail_json, ip, created_at
         FROM audit_log WHERE target_type = ? AND target_id = ? AND action = ?
         ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(target_type)
    .bind(target_id)
    .bind(action)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn for_target(
    pool: &AnyPool,
    target_type: &str,
    target_id: &str,
) -> Result<Vec<AuditRecord>> {
    let rows = crate::db::query_as::<AuditRecord>(
        "SELECT id, actor, action, target_type, target_id, detail_json, ip, created_at
         FROM audit_log WHERE target_type = ? AND target_id = ?
         ORDER BY created_at DESC, id DESC",
    )
    .bind(target_type)
    .bind(target_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}
