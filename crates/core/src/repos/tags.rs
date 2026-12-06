//! Tags: namespaced (`year:1998`) or plain.

use serde::Serialize;
use sqlx::{AnyConnection, AnyPool};

use crate::access::Access;
use crate::error::Result;
use crate::ids::new_id;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct TagRecord {
    pub id: String,
    pub namespace: String,
    pub value: String,
}

/// Return the id of a tag, creating it if needed.
pub async fn ensure(pool: &AnyPool, namespace: &str, value: &str) -> Result<String> {
    // Cheap read first; the insert is race-safe via the unique constraint.
    if let Some(id) =
        crate::db::query_scalar::<String>("SELECT id FROM tags WHERE namespace = ? AND value = ?")
            .bind(namespace)
            .bind(value)
            .fetch_optional(pool)
            .await?
    {
        return Ok(id);
    }

    let id = new_id();
    crate::db::query(
        "INSERT INTO tags (id, namespace, value) VALUES (?, ?, ?)
         ON CONFLICT (namespace, value) DO NOTHING",
    )
    .bind(&id)
    .bind(namespace)
    .bind(value)
    .execute(pool)
    .await?;

    let id: String =
        crate::db::query_scalar("SELECT id FROM tags WHERE namespace = ? AND value = ?")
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

pub async fn attach_item(pool: &AnyPool, item_id: &str, tag_id: &str) -> Result<()> {
    crate::db::query(
        "INSERT INTO item_tags (item_id, tag_id) VALUES (?, ?)
         ON CONFLICT (item_id, tag_id) DO NOTHING",
    )
    .bind(item_id)
    .bind(tag_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn ensure_tx(conn: &mut AnyConnection, namespace: &str, value: &str) -> Result<String> {
    if let Some(id) =
        crate::db::query_scalar::<String>("SELECT id FROM tags WHERE namespace = ? AND value = ?")
            .bind(namespace)
            .bind(value)
            .fetch_optional(&mut *conn)
            .await?
    {
        return Ok(id);
    }
    let id = new_id();
    crate::db::query(
        "INSERT INTO tags (id, namespace, value) VALUES (?, ?, ?)
         ON CONFLICT (namespace, value) DO NOTHING",
    )
    .bind(&id)
    .bind(namespace)
    .bind(value)
    .execute(&mut *conn)
    .await?;
    let id: String =
        crate::db::query_scalar("SELECT id FROM tags WHERE namespace = ? AND value = ?")
            .bind(namespace)
            .bind(value)
            .fetch_one(&mut *conn)
            .await?;
    Ok(id)
}

pub async fn attach_item_tx(conn: &mut AnyConnection, item_id: &str, tag_id: &str) -> Result<()> {
    crate::db::query(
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
pub async fn tag_item(pool: &AnyPool, item_id: &str, tag: &str) -> Result<String> {
    let (namespace, value) = split_tag(tag);
    let tag_id = ensure(pool, namespace, value).await?;
    attach_item(pool, item_id, &tag_id).await?;
    Ok(tag_id)
}

pub async fn for_item(pool: &AnyPool, item_id: &str) -> Result<Vec<TagRecord>> {
    let rows = crate::db::query_as::<TagRecord>(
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

/// Look up one tag by its `namespace:value` form.
pub async fn get_by_name(
    pool: &AnyPool,
    namespace: &str,
    value: &str,
) -> Result<Option<TagRecord>> {
    let row = crate::db::query_as::<TagRecord>(
        "SELECT id, namespace, value FROM tags WHERE namespace = ? AND value = ?",
    )
    .bind(namespace)
    .bind(value)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn count(pool: &AnyPool) -> Result<i64> {
    let count: i64 = crate::db::query_scalar("SELECT COUNT(*) FROM tags")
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
    pool: &AnyPool,
    namespace: Option<&str>,
    limit: i64,
    access: Access,
) -> Result<Vec<TagCount>> {
    // Counts only include items the caller may list. Tags with no such item
    // keep a zero count for privileged callers (admin sees orphans) and are
    // dropped for everyone else so a tag name cannot reveal a hidden item.
    let having = if access.is_privileged() {
        ""
    } else {
        "HAVING COUNT(i.id) > 0"
    };
    let sql = format!(
        "SELECT t.namespace, t.value, COUNT(i.id) AS count
         FROM tags t
         LEFT JOIN item_tags it ON it.tag_id = t.id
         LEFT JOIN items i ON i.id = it.item_id AND {}
         WHERE (? IS NULL OR t.namespace = ?)
         GROUP BY t.id, t.namespace, t.value
         {having}
         ORDER BY count DESC, t.namespace ASC, t.value ASC
         LIMIT ?",
        access.item_clause("i", true)
    );
    let rows = crate::db::query_as::<TagCount>(&sql)
        .bind(namespace)
        .bind(namespace)
        .bind(limit.clamp(1, 1000))
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Number of live items carrying a tag.
pub async fn item_count(
    pool: &AnyPool,
    namespace: &str,
    value: &str,
    access: Access,
) -> Result<i64> {
    let sql = format!(
        "SELECT COUNT(*) FROM item_tags it
         JOIN tags t ON t.id = it.tag_id
         JOIN items i ON i.id = it.item_id AND {}
         WHERE t.namespace = ? AND t.value = ?",
        access.item_clause("i", true)
    );
    let count: i64 = crate::db::query_scalar(&sql)
        .bind(namespace)
        .bind(value)
        .fetch_one(pool)
        .await?;
    Ok(count)
}

/// Tags that appear on items also carrying `namespace:value`.
pub async fn co_occurring(
    pool: &AnyPool,
    namespace: &str,
    value: &str,
    limit: i64,
    access: Access,
) -> Result<Vec<TagCount>> {
    let sql = format!(
        "SELECT t2.namespace, t2.value, COUNT(*) AS count
         FROM item_tags it1
         JOIN tags t1 ON t1.id = it1.tag_id
         JOIN items i ON i.id = it1.item_id AND {}
         JOIN item_tags it2 ON it2.item_id = it1.item_id
         JOIN tags t2 ON t2.id = it2.tag_id
         WHERE t1.namespace = ? AND t1.value = ? AND t2.id <> t1.id
         GROUP BY t2.id, t2.namespace, t2.value
         ORDER BY count DESC, t2.namespace ASC, t2.value ASC
         LIMIT ?",
        access.item_clause("i", true)
    );
    let rows = crate::db::query_as::<TagCount>(&sql)
        .bind(namespace)
        .bind(value)
        .bind(limit.clamp(1, 100))
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn namespaces(pool: &AnyPool) -> Result<Vec<String>> {
    let rows: Vec<String> =
        crate::db::query_scalar("SELECT DISTINCT namespace FROM tags ORDER BY namespace")
            .fetch_all(pool)
            .await?;
    Ok(rows)
}

pub async fn detach_item(pool: &AnyPool, item_id: &str, tag_id: &str) -> Result<()> {
    crate::db::query("DELETE FROM item_tags WHERE item_id = ? AND tag_id = ?")
        .bind(item_id)
        .bind(tag_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Remove a `namespace:value` tag from an item.
pub async fn untag_item(pool: &AnyPool, item_id: &str, tag: &str) -> Result<bool> {
    let (namespace, value) = split_tag(tag);
    let result = crate::db::query(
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
