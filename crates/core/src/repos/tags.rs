//! Tags: namespaced (`year:1998`) or plain.

use sqlx::SqlitePool;

use crate::error::Result;
use crate::ids::new_id;

#[derive(Debug, Clone, sqlx::FromRow)]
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
