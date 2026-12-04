//! Collections and collection membership.

use sqlx::SqlitePool;

use crate::error::{CoreError, Result};
use crate::ids::{new_id, now_ms};

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct CollectionRecord {
    pub id: String,
    pub parent_id: Option<String>,
    pub slug: String,
    pub name: String,
    pub description: Option<String>,
    pub default_tier: Option<String>,
    pub rules_json: Option<String>,
    pub visibility: String,
    pub created_at: i64,
    pub updated_at: i64,
}

pub async fn create(
    pool: &SqlitePool,
    slug: &str,
    name: &str,
    description: Option<&str>,
    parent_id: Option<&str>,
) -> Result<String> {
    let id = new_id();
    let now = now_ms();
    let result = sqlx::query(
        "INSERT INTO collections
             (id, parent_id, slug, name, description, visibility, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, 'public', ?, ?)",
    )
    .bind(&id)
    .bind(parent_id)
    .bind(slug)
    .bind(name)
    .bind(description)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await;

    match result {
        Ok(_) => Ok(id),
        Err(sqlx::Error::Database(err)) if err.is_unique_violation() => Err(CoreError::Conflict(
            format!("collection slug {slug:?} already exists"),
        )),
        Err(err) => Err(CoreError::Database(err)),
    }
}

pub async fn get(pool: &SqlitePool, id: &str) -> Result<Option<CollectionRecord>> {
    let row = sqlx::query_as::<_, CollectionRecord>(
        "SELECT id, parent_id, slug, name, description, default_tier, rules_json,
                visibility, created_at, updated_at
         FROM collections WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_by_slug(pool: &SqlitePool, slug: &str) -> Result<Option<CollectionRecord>> {
    let row = sqlx::query_as::<_, CollectionRecord>(
        "SELECT id, parent_id, slug, name, description, default_tier, rules_json,
                visibility, created_at, updated_at
         FROM collections WHERE slug = ?",
    )
    .bind(slug)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn list(pool: &SqlitePool) -> Result<Vec<CollectionRecord>> {
    let rows = sqlx::query_as::<_, CollectionRecord>(
        "SELECT id, parent_id, slug, name, description, default_tier, rules_json,
                visibility, created_at, updated_at
         FROM collections ORDER BY name ASC, id ASC",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn attach_item(pool: &SqlitePool, item_id: &str, collection_id: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO item_collections (item_id, collection_id) VALUES (?, ?)
         ON CONFLICT (item_id, collection_id) DO NOTHING",
    )
    .bind(item_id)
    .bind(collection_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn detach_item(pool: &SqlitePool, item_id: &str, collection_id: &str) -> Result<()> {
    sqlx::query("DELETE FROM item_collections WHERE item_id = ? AND collection_id = ?")
        .bind(item_id)
        .bind(collection_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn item_count(pool: &SqlitePool, collection_id: &str) -> Result<i64> {
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM item_collections WHERE collection_id = ?")
            .bind(collection_id)
            .fetch_one(pool)
            .await?;
    Ok(count)
}
