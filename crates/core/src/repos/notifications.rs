//! Operator notifications and acknowledgement state.
//!
//! Rows are the durable record. Webhook delivery is best-effort and happens in
//! a detached task after the insert; a slow or unreachable endpoint never
//! blocks ingest, a job or an admin request.

use crate::db::QueryBuilder;
use serde::Serialize;
use serde_json::Value;
use sqlx::AnyPool;

use crate::db::DbBool;
use crate::error::Result;
use crate::ids::{new_id, now_ms};

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct NotificationRecord {
    pub id: String,
    pub level: String,
    pub code: String,
    pub message: String,
    pub detail_json: Option<String>,
    pub acknowledged: DbBool,
    pub created_at: i64,
}

impl NotificationRecord {
    pub fn detail(&self) -> Option<Value> {
        self.detail_json
            .as_deref()
            .and_then(|json| serde_json::from_str(json).ok())
    }
}

const COLUMNS: &str = "id, level, code, message, detail_json, acknowledged, created_at";

/// Write a notification row and schedule webhook delivery when configured.
///
/// The insert is synchronous with respect to the caller (it is a local SQLite
/// write); delivery is not.
pub async fn insert(
    pool: &AnyPool,
    level: &str,
    code: &str,
    message: &str,
    detail: Option<&Value>,
) -> Result<NotificationRecord> {
    let record = NotificationRecord {
        id: new_id(),
        level: level.trim().to_ascii_lowercase(),
        code: code.trim().to_string(),
        message: message.trim().to_string(),
        detail_json: detail.map(Value::to_string),
        acknowledged: DbBool(false),
        created_at: now_ms(),
    };
    crate::db::query(
        "INSERT INTO notifications (id, level, code, message, detail_json, acknowledged, created_at)
         VALUES (?, ?, ?, ?, ?, 0, ?)",
    )
    .bind(&record.id)
    .bind(&record.level)
    .bind(&record.code)
    .bind(&record.message)
    .bind(record.detail_json.as_deref())
    .bind(record.created_at)
    .execute(pool)
    .await?;

    crate::notify::dispatch(&record);
    Ok(record)
}

pub async fn get(pool: &AnyPool, id: &str) -> Result<Option<NotificationRecord>> {
    let sql = format!("SELECT {COLUMNS} FROM notifications WHERE id = ?");
    Ok(crate::db::query_as::<NotificationRecord>(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?)
}

pub async fn list(
    pool: &AnyPool,
    unread_only: bool,
    limit: i64,
    offset: i64,
) -> Result<Vec<NotificationRecord>> {
    let limit = limit.clamp(1, 200);
    let mut query = QueryBuilder::new("SELECT ");
    query.push(COLUMNS);
    query.push(" FROM notifications");
    if unread_only {
        query.push(" WHERE acknowledged = 0");
    }
    query
        .push(" ORDER BY created_at DESC, id DESC LIMIT ")
        .push_bind(limit)
        .push(" OFFSET ")
        .push_bind(offset.max(0));
    Ok(query
        .build_query_as::<NotificationRecord>()
        .fetch_all(pool)
        .await?)
}

pub async fn unread_count(pool: &AnyPool) -> Result<i64> {
    let count: i64 =
        crate::db::query_scalar("SELECT COUNT(*) FROM notifications WHERE acknowledged = 0")
            .fetch_one(pool)
            .await?;
    Ok(count)
}

pub async fn mark_ids(pool: &AnyPool, ids: &[String]) -> Result<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    let mut query = QueryBuilder::new(
        "UPDATE notifications SET acknowledged = 1 WHERE acknowledged = 0 AND id IN (",
    );
    let mut separated = query.separated(", ");
    for id in ids {
        separated.push_bind(id);
    }
    separated.push_unseparated(")");
    let result = query.build().execute(pool).await?;
    Ok(result.rows_affected())
}

pub async fn mark_all(pool: &AnyPool) -> Result<u64> {
    let result =
        crate::db::query("UPDATE notifications SET acknowledged = 1 WHERE acknowledged = 0")
            .execute(pool)
            .await?;
    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detail_falls_back_to_none_on_invalid_json() {
        let record = NotificationRecord {
            id: "n".to_string(),
            level: "warn".to_string(),
            code: "x".to_string(),
            message: "m".to_string(),
            detail_json: Some("not json".to_string()),
            acknowledged: DbBool(false),
            created_at: 0,
        };
        assert!(record.detail().is_none());
    }
}
