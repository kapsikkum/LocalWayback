//! Collections and collection membership.

use serde::Serialize;
use sqlx::{AnyConnection, AnyPool};

use crate::access::Access;
use crate::error::{CoreError, Result};
use crate::ids::{new_id, now_ms};

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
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

/// A collection plus its live item count and stored bytes.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct CollectionSummary {
    pub id: String,
    pub parent_id: Option<String>,
    pub slug: String,
    pub name: String,
    pub description: Option<String>,
    pub default_tier: Option<String>,
    pub visibility: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub count: i64,
    pub bytes: i64,
}

/// Collections with live membership counts, ordered by name.
pub async fn list_with_counts(pool: &AnyPool, access: Access) -> Result<Vec<CollectionSummary>> {
    let sql = format!(
        "SELECT c.id, c.parent_id, c.slug, c.name, c.description, c.default_tier,
                c.visibility, c.created_at, c.updated_at,
                COUNT(i.id) AS count, CAST(COALESCE(SUM(i.size_bytes), 0) AS BIGINT) AS bytes
         FROM collections c
         LEFT JOIN item_collections ic ON ic.collection_id = c.id
         LEFT JOIN items i ON i.id = ic.item_id AND {}
         WHERE {}
         GROUP BY c.id
         ORDER BY c.name ASC, c.id ASC",
        access.item_clause("i", true),
        access.collection_clause("c")
    );
    let rows = crate::db::query_as::<CollectionSummary>(&sql)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Ancestors from the root down to `id`, following `parent_id`.
pub async fn ancestors(pool: &AnyPool, id: &str) -> Result<Vec<CollectionRecord>> {
    let mut chain = Vec::new();
    let mut current = get(pool, id).await?;
    let mut guard = 0;
    while let Some(collection) = current {
        let parent = collection.parent_id.clone();
        chain.push(collection);
        guard += 1;
        if guard > 64 {
            break;
        }
        current = match parent {
            Some(parent) => get(pool, &parent).await?,
            None => None,
        };
    }
    chain.reverse();
    Ok(chain)
}

pub async fn create(
    pool: &AnyPool,
    slug: &str,
    name: &str,
    description: Option<&str>,
    parent_id: Option<&str>,
    visibility: &str,
) -> Result<String> {
    let id = new_id();
    let now = now_ms();
    let result = crate::db::query(
        "INSERT INTO collections
             (id, parent_id, slug, name, description, visibility, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(parent_id)
    .bind(slug)
    .bind(name)
    .bind(description)
    .bind(visibility)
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

pub async fn get_visible(
    pool: &AnyPool,
    id: &str,
    access: Access,
) -> Result<Option<CollectionRecord>> {
    let sql = format!(
        "SELECT id, parent_id, slug, name, description, default_tier, rules_json,
                visibility, created_at, updated_at
         FROM collections WHERE id = ? AND {}",
        access.collection_clause("")
    );
    let row = crate::db::query_as::<CollectionRecord>(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

pub async fn get_visible_by_slug(
    pool: &AnyPool,
    slug: &str,
    access: Access,
) -> Result<Option<CollectionRecord>> {
    let sql = format!(
        "SELECT id, parent_id, slug, name, description, default_tier, rules_json,
                visibility, created_at, updated_at
         FROM collections WHERE slug = ? AND {}",
        access.collection_clause("")
    );
    let row = crate::db::query_as::<CollectionRecord>(&sql)
        .bind(slug)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

pub async fn get(pool: &AnyPool, id: &str) -> Result<Option<CollectionRecord>> {
    let row = crate::db::query_as::<CollectionRecord>(
        "SELECT id, parent_id, slug, name, description, default_tier, rules_json,
                visibility, created_at, updated_at
         FROM collections WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_by_slug(pool: &AnyPool, slug: &str) -> Result<Option<CollectionRecord>> {
    let row = crate::db::query_as::<CollectionRecord>(
        "SELECT id, parent_id, slug, name, description, default_tier, rules_json,
                visibility, created_at, updated_at
         FROM collections WHERE slug = ?",
    )
    .bind(slug)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Resolve a collection slug (preferred) or ULID to its record.
pub async fn resolve(pool: &AnyPool, value: &str) -> Result<Option<CollectionRecord>> {
    if let Some(found) = get_by_slug(pool, value).await? {
        return Ok(Some(found));
    }
    get(pool, value).await
}

/// Resolve a slug or id among collections the caller may read.
pub async fn resolve_visible(
    pool: &AnyPool,
    value: &str,
    access: Access,
) -> Result<Option<CollectionRecord>> {
    if let Some(found) = get_visible_by_slug(pool, value, access).await? {
        return Ok(Some(found));
    }
    get_visible(pool, value, access).await
}

pub async fn list(pool: &AnyPool) -> Result<Vec<CollectionRecord>> {
    let rows = crate::db::query_as::<CollectionRecord>(
        "SELECT id, parent_id, slug, name, description, default_tier, rules_json,
                visibility, created_at, updated_at
         FROM collections ORDER BY name ASC, id ASC",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn attach_item(pool: &AnyPool, item_id: &str, collection_id: &str) -> Result<()> {
    crate::db::query(
        "INSERT INTO item_collections (item_id, collection_id) VALUES (?, ?)
         ON CONFLICT (item_id, collection_id) DO NOTHING",
    )
    .bind(item_id)
    .bind(collection_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn attach_item_tx(
    conn: &mut AnyConnection,
    item_id: &str,
    collection_id: &str,
) -> Result<()> {
    crate::db::query(
        "INSERT INTO item_collections (item_id, collection_id) VALUES (?, ?)
         ON CONFLICT (item_id, collection_id) DO NOTHING",
    )
    .bind(item_id)
    .bind(collection_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub async fn detach_item(pool: &AnyPool, item_id: &str, collection_id: &str) -> Result<()> {
    crate::db::query("DELETE FROM item_collections WHERE item_id = ? AND collection_id = ?")
        .bind(item_id)
        .bind(collection_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Items in a collection that the caller may list.
pub async fn item_count(pool: &AnyPool, collection_id: &str, access: Access) -> Result<i64> {
    let sql = format!(
        "SELECT COUNT(*) FROM item_collections ic
         JOIN items i ON i.id = ic.item_id
         WHERE ic.collection_id = ? AND {}",
        access.item_clause("i", true)
    );
    let count: i64 = crate::db::query_scalar(&sql)
        .bind(collection_id)
        .fetch_one(pool)
        .await?;
    Ok(count)
}

/// Validate a slug: URL-safe, lower-case, short.
pub fn valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 64
        && slug
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !slug.starts_with('-')
        && !slug.ends_with('-')
}

/// Patch a collection. `None` leaves a field unchanged.
pub async fn update(
    pool: &AnyPool,
    id: &str,
    name: Option<&str>,
    description: Option<&str>,
    parent_id: Option<Option<&str>>,
    default_tier: Option<&str>,
    visibility: Option<&str>,
) -> Result<Option<CollectionRecord>> {
    if let Some(Some(parent)) = parent_id
        && would_cycle(pool, id, parent).await?
    {
        return Err(CoreError::InvalidInput(
            "collection parent would create a cycle".to_string(),
        ));
    }

    let result = crate::db::query(
        "UPDATE collections SET
             name = COALESCE(?, name),
             description = COALESCE(?, description),
             parent_id = CASE WHEN ? THEN ? ELSE parent_id END,
             default_tier = COALESCE(?, default_tier),
             visibility = COALESCE(?, visibility),
             updated_at = ?
         WHERE id = ?",
    )
    .bind(name)
    .bind(description)
    .bind(parent_id.is_some())
    .bind(parent_id.flatten())
    .bind(default_tier)
    .bind(visibility)
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;
    if result.rows_affected() == 0 {
        return Ok(None);
    }
    get(pool, id).await
}

/// True when setting `parent_id` on `id` would form a cycle.
pub async fn would_cycle(pool: &AnyPool, id: &str, parent_id: &str) -> Result<bool> {
    let mut current = Some(parent_id.to_string());
    let mut hops = 0;
    while let Some(candidate) = current {
        if candidate == id {
            return Ok(true);
        }
        hops += 1;
        if hops > 128 {
            return Err(CoreError::Conflict(
                "collection hierarchy is deeper than 128 levels".to_string(),
            ));
        }
        current = crate::db::query_scalar::<Option<String>>(
            "SELECT parent_id FROM collections WHERE id = ?",
        )
        .bind(&candidate)
        .fetch_optional(pool)
        .await?
        .flatten();
    }
    Ok(false)
}

pub async fn list_visible(pool: &AnyPool, access: Access) -> Result<Vec<CollectionRecord>> {
    let sql = format!(
        "SELECT id, parent_id, slug, name, description, default_tier, rules_json,
                visibility, created_at, updated_at
         FROM collections WHERE {} ORDER BY name ASC, id ASC",
        access.collection_clause("")
    );
    let rows = crate::db::query_as::<CollectionRecord>(&sql)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn children_with_visibility(
    pool: &AnyPool,
    parent_id: Option<&str>,
    access: Access,
) -> Result<Vec<CollectionRecord>> {
    let clause = access.collection_clause("");
    let sql = format!(
        "SELECT id, parent_id, slug, name, description, default_tier, rules_json,
                visibility, created_at, updated_at
         FROM collections WHERE parent_id IS ? AND {clause} ORDER BY name"
    );
    let rows = crate::db::query_as::<CollectionRecord>(&sql)
        .bind(parent_id)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn children(pool: &AnyPool, parent_id: Option<&str>) -> Result<Vec<CollectionRecord>> {
    let rows = match parent_id {
        Some(parent) => {
            crate::db::query_as::<CollectionRecord>(
                "SELECT id, parent_id, slug, name, description, default_tier, rules_json,
                        visibility, created_at, updated_at
                 FROM collections WHERE parent_id = ? ORDER BY name",
            )
            .bind(parent)
            .fetch_all(pool)
            .await?
        }
        None => {
            crate::db::query_as::<CollectionRecord>(
                "SELECT id, parent_id, slug, name, description, default_tier, rules_json,
                        visibility, created_at, updated_at
                 FROM collections WHERE parent_id IS NULL ORDER BY name",
            )
            .fetch_all(pool)
            .await?
        }
    };
    Ok(rows)
}

/// Delete a collection only when it has no children and no items.
pub async fn delete(pool: &AnyPool, id: &str) -> Result<bool> {
    let children: i64 =
        crate::db::query_scalar("SELECT COUNT(*) FROM collections WHERE parent_id = ?")
            .bind(id)
            .fetch_one(pool)
            .await?;
    if children > 0 {
        return Err(CoreError::Conflict(
            "collection has child collections".to_string(),
        ));
    }
    let items: i64 =
        crate::db::query_scalar("SELECT COUNT(*) FROM item_collections WHERE collection_id = ?")
            .bind(id)
            .fetch_one(pool)
            .await?;
    if items > 0 {
        return Err(CoreError::Conflict(
            "collection still contains items".to_string(),
        ));
    }
    let result = crate::db::query("DELETE FROM collections WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() == 1)
}

/// Collections an item belongs to.
pub async fn for_item(pool: &AnyPool, item_id: &str) -> Result<Vec<CollectionRecord>> {
    let rows = crate::db::query_as::<CollectionRecord>(
        "SELECT c.id, c.parent_id, c.slug, c.name, c.description, c.default_tier,
                c.rules_json, c.visibility, c.created_at, c.updated_at
         FROM collections c
         JOIN item_collections ic ON ic.collection_id = c.id
         WHERE ic.item_id = ?
         ORDER BY c.name, c.id",
    )
    .bind(item_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}
