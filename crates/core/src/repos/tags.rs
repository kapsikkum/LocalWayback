//! Tags: namespaced (`year:1998`) or plain.

use serde::Serialize;
use sqlx::{SqliteConnection, SqlitePool};

use crate::error::Result;
use crate::ids::new_id;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct TagRecord {
    pub id: String,
    pub namespace: String,
    pub value: String,
}

/// Return the id of a tag, creating it if needed.
pub async fn ensure(pool: &SqlitePool, namespace: &str, value: &str) -> Result<String> {
    // Cheap read first; the insert is race-safe via the unique constraint.
    if let Some(id) =
        sqlx::query_scalar::<_, String>("SELECT id FROM tags WHERE namespace = ? AND value = ?")
            .bind(namespace)
            .bind(value)
            .fetch_optional(pool)
            .await?
    {
        return Ok(id);
    }

    let id = new_id();
    sqlx::query(
        "INSERT INTO tags (id, namespace, value) VALUES (?, ?, ?)
         ON CONFLICT (namespace, value) DO NOTHING",
    )
    .bind(&id)
    .bind(namespace)
    .bind(value)
    .execute(pool)
    .await?;

    let id: String = sqlx::query_scalar("SELECT id FROM tags WHERE namespace = ? AND value = ?")
        .bind(namespace)
        .bind(value)
        .fetch_one(pool)
        .await?;
    Ok(id)
}

/// Parse `namespace:value` (namespace `""` for a plain tag).
pub fn split_tag(tag: &str) -> (&str, &str) {
    match tag.split_once(':') {
        Some((namespace, value)) => (namespace, value),
        None => ("", tag),
    }
}

pub async fn attach_item(pool: &SqlitePool, item_id: &str, tag_id: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO item_tags (item_id, tag_id) VALUES (?, ?)
         ON CONFLICT (item_id, tag_id) DO NOTHING",
    )
    .bind(item_id)
    .bind(tag_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn ensure_tx(
    conn: &mut SqliteConnection,
    namespace: &str,
    value: &str,
) -> Result<String> {
    if let Some(id) =
        sqlx::query_scalar::<_, String>("SELECT id FROM tags WHERE namespace = ? AND value = ?")
            .bind(namespace)
            .bind(value)
            .fetch_optional(&mut *conn)
            .await?
    {
        return Ok(id);
    }
    let id = new_id();
    sqlx::query(
        "INSERT INTO tags (id, namespace, value) VALUES (?, ?, ?)
         ON CONFLICT (namespace, value) DO NOTHING",
    )
    .bind(&id)
    .bind(namespace)
    .bind(value)
    .execute(&mut *conn)
    .await?;
    let id: String = sqlx::query_scalar("SELECT id FROM tags WHERE namespace = ? AND value = ?")
        .bind(namespace)
        .bind(value)
        .fetch_one(&mut *conn)
        .await?;
    Ok(id)
}

pub async fn attach_item_tx(
    conn: &mut SqliteConnection,
    item_id: &str,
    tag_id: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO item_tags (item_id, tag_id) VALUES (?, ?)
         ON CONFLICT (item_id, tag_id) DO NOTHING",
    )
    .bind(item_id)
    .bind(tag_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Attach a `namespace:value` tag string to an item.
pub async fn tag_item(pool: &SqlitePool, item_id: &str, tag: &str) -> Result<String> {
    let (namespace, value) = split_tag(tag);
    let tag_id = ensure(pool, namespace, value).await?;
    attach_item(pool, item_id, &tag_id).await?;
    Ok(tag_id)
}

pub async fn for_item(pool: &SqlitePool, item_id: &str) -> Result<Vec<TagRecord>> {
    let rows = sqlx::query_as::<_, TagRecord>(
        "SELECT t.id, t.namespace, t.value
         FROM tags t JOIN item_tags it ON it.tag_id = t.id
         WHERE it.item_id = ?
         ORDER BY t.namespace, t.value",
    )
    .bind(item_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn count(pool: &SqlitePool) -> Result<i64> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tags")
        .fetch_one(pool)
        .await?;
    Ok(count)
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct TagCount {
    pub namespace: String,
    pub value: String,
    pub count: i64,
}

/// Tags ordered by usage, optionally restricted to one namespace.
pub async fn list_with_counts(
    pool: &SqlitePool,
    namespace: Option<&str>,
    limit: i64,
) -> Result<Vec<TagCount>> {
    let rows = sqlx::query_as::<_, TagCount>(
        "SELECT t.namespace, t.value, COUNT(it.item_id) AS count
         FROM tags t LEFT JOIN item_tags it ON it.tag_id = t.id
         WHERE (? IS NULL OR t.namespace = ?)
         GROUP BY t.id, t.namespace, t.value
         ORDER BY count DESC, t.namespace ASC, t.value ASC
         LIMIT ?",
    )
    .bind(namespace)
    .bind(namespace)
    .bind(limit.clamp(1, 1000))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn namespaces(pool: &SqlitePool) -> Result<Vec<String>> {
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT DISTINCT namespace FROM tags ORDER BY namespace")
            .fetch_all(pool)
            .await?;
    Ok(rows)
}

pub async fn detach_item(pool: &SqlitePool, item_id: &str, tag_id: &str) -> Result<()> {
    sqlx::query("DELETE FROM item_tags WHERE item_id = ? AND tag_id = ?")
        .bind(item_id)
        .bind(tag_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Remove a `namespace:value` tag from an item.
pub async fn untag_item(pool: &SqlitePool, item_id: &str, tag: &str) -> Result<bool> {
    let (namespace, value) = split_tag(tag);
    let result = sqlx::query(
        "DELETE FROM item_tags
         WHERE item_id = ?
           AND tag_id IN (SELECT id FROM tags WHERE namespace = ? AND value = ?)",
    )
    .bind(item_id)
    .bind(namespace)
    .bind(value)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Validate a tag string before storing it as metadata.
pub fn valid_tag(tag: &str) -> bool {
    if tag.is_empty() || tag.len() > 128 {
        return false;
    }
    if tag.chars().any(|c| c.is_control() || c == '\0') {
        return false;
    }
    let (namespace, value) = split_tag(tag);
    !value.is_empty()
        && namespace.len() <= 64
        && value.len() <= 128
        && namespace
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}
