//! Archive items, origin fixity checks and derivatives.

use sqlx::SqlitePool;

use crate::error::{CoreError, Result};
use crate::ids::{new_id, now_ms};

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ItemRecord {
    pub id: String,
    pub title: String,
    pub description: Option<String>,
    pub original_filename: Option<String>,
    pub primary_blob_hash: Option<String>,
    pub media_kind: Option<String>,
    pub mime: Option<String>,
    pub source_type: String,
    pub origin: String,
    pub origin_verified: String,
    pub source_ref: Option<String>,
    pub provenance_json: Option<String>,
    pub metadata_json: Option<String>,
    pub visibility: String,
    pub embargo_until: Option<i64>,
    pub pinned: bool,
    pub version_of: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub deleted_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct NewItem {
    pub title: String,
    pub description: Option<String>,
    pub original_filename: Option<String>,
    pub primary_blob_hash: Option<String>,
    pub media_kind: Option<String>,
    pub mime: Option<String>,
    pub source_type: String,
    pub origin: String,
    pub source_ref: Option<String>,
    pub provenance_json: Option<String>,
    pub metadata_json: Option<String>,
    pub visibility: String,
    pub pinned: bool,
}

impl NewItem {
    pub fn new(
        title: impl Into<String>,
        source_type: impl Into<String>,
        origin: impl Into<String>,
    ) -> Self {
        Self {
            title: title.into(),
            description: None,
            original_filename: None,
            primary_blob_hash: None,
            media_kind: None,
            mime: None,
            source_type: source_type.into(),
            origin: origin.into(),
            source_ref: None,
            provenance_json: None,
            metadata_json: None,
            visibility: "public".to_string(),
            pinned: false,
        }
    }
}

const ITEM_COLUMNS: &str = "id, title, description, original_filename, primary_blob_hash,
     media_kind, mime, source_type, origin, origin_verified, source_ref,
     provenance_json, metadata_json, visibility, embargo_until, pinned,
     version_of, created_at, updated_at, deleted_at";

pub async fn insert(pool: &SqlitePool, item: &NewItem) -> Result<String> {
    let id = new_id();
    let now = now_ms();
    sqlx::query(
        "INSERT INTO items
             (id, title, description, original_filename, primary_blob_hash,
              media_kind, mime, source_type, origin, origin_verified, source_ref,
              provenance_json, metadata_json, visibility, pinned,
              created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'not_checked', ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&item.title)
    .bind(item.description.as_deref())
    .bind(item.original_filename.as_deref())
    .bind(item.primary_blob_hash.as_deref())
    .bind(item.media_kind.as_deref())
    .bind(item.mime.as_deref())
    .bind(&item.source_type)
    .bind(&item.origin)
    .bind(item.source_ref.as_deref())
    .bind(item.provenance_json.as_deref())
    .bind(item.metadata_json.as_deref())
    .bind(&item.visibility)
    .bind(item.pinned)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(id)
}

pub async fn get(pool: &SqlitePool, id: &str) -> Result<Option<ItemRecord>> {
    let sql = format!("SELECT {ITEM_COLUMNS} FROM items WHERE id = ?");
    let row = sqlx::query_as::<_, ItemRecord>(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

pub async fn set_pinned(pool: &SqlitePool, id: &str, pinned: bool) -> Result<()> {
    let result = sqlx::query("UPDATE items SET pinned = ?, updated_at = ? WHERE id = ?")
        .bind(pinned)
        .bind(now_ms())
        .bind(id)
        .execute(pool)
        .await?;
    if result.rows_affected() == 0 {
        return Err(CoreError::NotFound(format!("item {id}")));
    }
    Ok(())
}

pub async fn soft_delete(pool: &SqlitePool, id: &str) -> Result<()> {
    let result = sqlx::query("UPDATE items SET deleted_at = ?, updated_at = ? WHERE id = ?")
        .bind(now_ms())
        .bind(now_ms())
        .bind(id)
        .execute(pool)
        .await?;
    if result.rows_affected() == 0 {
        return Err(CoreError::NotFound(format!("item {id}")));
    }
    Ok(())
}

pub async fn list_by_collection(
    pool: &SqlitePool,
    collection_id: &str,
    limit: i64,
    offset: i64,
) -> Result<Vec<ItemRecord>> {
    let sql = "SELECT i.id, i.title, i.description, i.original_filename, i.primary_blob_hash,
                i.media_kind, i.mime, i.source_type, i.origin, i.origin_verified,
                i.source_ref, i.provenance_json, i.metadata_json, i.visibility,
                i.embargo_until, i.pinned, i.version_of, i.created_at, i.updated_at,
                i.deleted_at
         FROM items i
         JOIN item_collections ic ON ic.item_id = i.id
         WHERE ic.collection_id = ? AND i.deleted_at IS NULL
         ORDER BY i.created_at DESC, i.id DESC LIMIT ? OFFSET ?"
        .to_string();
    let rows = sqlx::query_as::<_, ItemRecord>(&sql)
        .bind(collection_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn count(pool: &SqlitePool) -> Result<i64> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM items WHERE deleted_at IS NULL")
        .fetch_one(pool)
        .await?;
    Ok(count)
}

pub async fn find_by_blob(pool: &SqlitePool, blake3_hex: &str) -> Result<Vec<ItemRecord>> {
    let sql = format!(
        "SELECT {ITEM_COLUMNS} FROM items
         WHERE primary_blob_hash = ? AND deleted_at IS NULL
         ORDER BY created_at DESC"
    );
    let rows = sqlx::query_as::<_, ItemRecord>(&sql)
        .bind(blake3_hex)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct OriginCheckRecord {
    pub id: String,
    pub item_id: String,
    pub algorithm: String,
    pub expected: Option<String>,
    pub actual: Option<String>,
    pub verdict: String,
    pub source_url: Option<String>,
    pub checked_at: i64,
}

/// Record (or refresh) an upstream fixity claim for an item.
pub async fn upsert_origin_check(
    pool: &SqlitePool,
    item_id: &str,
    algorithm: &str,
    expected: Option<&str>,
    actual: Option<&str>,
    verdict: &str,
    source_url: Option<&str>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO origin_checks
             (id, item_id, algorithm, expected, actual, verdict, source_url, checked_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (item_id, algorithm) DO UPDATE SET
             expected = excluded.expected,
             actual = excluded.actual,
             verdict = excluded.verdict,
             source_url = excluded.source_url,
             checked_at = excluded.checked_at",
    )
    .bind(new_id())
    .bind(item_id)
    .bind(algorithm)
    .bind(expected)
    .bind(actual)
    .bind(verdict)
    .bind(source_url)
    .bind(now_ms())
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn origin_checks(pool: &SqlitePool, item_id: &str) -> Result<Vec<OriginCheckRecord>> {
    let rows = sqlx::query_as::<_, OriginCheckRecord>(
        "SELECT id, item_id, algorithm, expected, actual, verdict, source_url, checked_at
         FROM origin_checks WHERE item_id = ? ORDER BY algorithm",
    )
    .bind(item_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn upsert_derivative(
    pool: &SqlitePool,
    item_id: &str,
    kind: &str,
    params_json: &str,
    blob_hash: Option<&str>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO item_derivatives (item_id, kind, params_json, blob_hash, created_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT (item_id, kind, params_json) DO UPDATE SET
             blob_hash = excluded.blob_hash,
             created_at = excluded.created_at",
    )
    .bind(item_id)
    .bind(kind)
    .bind(params_json)
    .bind(blob_hash)
    .bind(now_ms())
    .execute(pool)
    .await?;
    Ok(())
}
