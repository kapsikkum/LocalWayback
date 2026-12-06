//! Archive items, origin fixity checks and derivatives.

use crate::db::QueryBuilder;
use serde::Serialize;
use sqlx::{AnyConnection, AnyPool};

use crate::access::Access;
use crate::db::DbBool;
use crate::error::{CoreError, Result};
use crate::ids::{new_id, now_ms};

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ItemRecord {
    pub id: String,
    pub title: String,
    pub description: Option<String>,
    pub original_filename: Option<String>,
    pub primary_blob_hash: Option<String>,
    pub media_kind: Option<String>,
    pub mime: Option<String>,
    pub mime_claimed: Option<String>,
    pub size_bytes: Option<i64>,
    pub source_type: String,
    pub origin: String,
    pub origin_verified: String,
    pub source_ref: Option<String>,
    pub source_path: Option<String>,
    pub provenance_json: Option<String>,
    pub metadata_json: Option<String>,
    pub visibility: String,
    pub embargo_until: Option<i64>,
    pub pinned: DbBool,
    pub version_of: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub deleted_at: Option<i64>,
    pub takedown_notice: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewItem {
    pub title: String,
    pub description: Option<String>,
    pub original_filename: Option<String>,
    pub primary_blob_hash: Option<String>,
    pub media_kind: Option<String>,
    /// Sniffed MIME.
    pub mime: Option<String>,
    /// Client-declared MIME (never trusted for rendering decisions).
    pub mime_claimed: Option<String>,
    pub size_bytes: Option<i64>,
    pub source_type: String,
    pub origin: String,
    pub source_ref: Option<String>,
    pub source_path: Option<String>,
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
            mime_claimed: None,
            size_bytes: None,
            source_type: source_type.into(),
            origin: origin.into(),
            source_ref: None,
            source_path: None,
            provenance_json: None,
            metadata_json: None,
            visibility: "public".to_string(),
            pinned: false,
        }
    }
}

const ITEM_COLUMNS: &str = "id, title, description, original_filename, primary_blob_hash,
     media_kind, mime, mime_claimed, size_bytes, source_type, origin, origin_verified,
     source_ref, source_path, provenance_json, metadata_json, visibility, embargo_until,
     pinned, version_of, created_at, updated_at, deleted_at, takedown_notice";

pub(crate) const ITEM_COLUMNS_I: &str =
    "i.id, i.title, i.description, i.original_filename, i.primary_blob_hash,
     i.media_kind, i.mime, i.mime_claimed, i.size_bytes, i.source_type, i.origin,
     i.origin_verified, i.source_ref, i.source_path, i.provenance_json, i.metadata_json,
     i.visibility, i.embargo_until, i.pinned, i.version_of, i.created_at, i.updated_at,
     i.deleted_at, i.takedown_notice";

/// Query filters for item listings.
#[derive(Debug, Clone, Default)]
pub struct ItemFilter {
    pub origin: Option<String>,
    pub media_kind: Option<String>,
    pub collection_id: Option<String>,
    /// `(namespace, value)`; pass `("", "plain")` for a plain tag.
    pub tag: Option<(String, String)>,
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
}

/// One page of items plus an opaque continuation cursor.
#[derive(Debug, Clone, Serialize)]
pub struct ItemPage {
    pub items: Vec<ItemRecord>,
    pub next_cursor: Option<String>,
}

pub fn encode_cursor(created_at: i64, id: &str) -> String {
    format!("{created_at}:{id}")
}

pub fn decode_cursor(cursor: &str) -> Result<(i64, String)> {
    let Some((created, id)) = cursor.split_once(':') else {
        return Err(CoreError::InvalidInput(
            "cursor must be <created_at_ms>:<item_id>".to_string(),
        ));
    };
    let created_at = created.parse::<i64>().map_err(|_| {
        CoreError::InvalidInput("cursor has an invalid timestamp component".to_string())
    })?;
    if id.is_empty() || id.len() > 64 {
        return Err(CoreError::InvalidInput(
            "cursor has an invalid item id".to_string(),
        ));
    }
    Ok((created_at, id.to_string()))
}

pub async fn insert(pool: &AnyPool, item: &NewItem) -> Result<String> {
    let mut conn = pool.acquire().await?;
    insert_tx(&mut conn, item).await
}

pub async fn insert_tx(conn: &mut AnyConnection, item: &NewItem) -> Result<String> {
    let id = new_id();
    let now = now_ms();
    crate::db::query(
        "INSERT INTO items
             (id, title, description, original_filename, primary_blob_hash,
              media_kind, mime, mime_claimed, size_bytes, source_type, origin,
              origin_verified, source_ref, source_path, provenance_json, metadata_json,
              visibility, pinned, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'not_checked', ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&item.title)
    .bind(item.description.as_deref())
    .bind(item.original_filename.as_deref())
    .bind(item.primary_blob_hash.as_deref())
    .bind(item.media_kind.as_deref())
    .bind(item.mime.as_deref())
    .bind(item.mime_claimed.as_deref())
    .bind(item.size_bytes)
    .bind(&item.source_type)
    .bind(&item.origin)
    .bind(item.source_ref.as_deref())
    .bind(item.source_path.as_deref())
    .bind(item.provenance_json.as_deref())
    .bind(item.metadata_json.as_deref())
    .bind(&item.visibility)
    .bind(DbBool(item.pinned))
    .bind(now)
    .bind(now)
    .execute(conn)
    .await?;
    Ok(id)
}

pub async fn get(pool: &AnyPool, id: &str) -> Result<Option<ItemRecord>> {
    let sql = format!("SELECT {ITEM_COLUMNS} FROM items WHERE id = ?");
    let row = crate::db::query_as::<ItemRecord>(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

/// Fetch one live item the caller may read by ID. Private, embargoed and
/// deleted rows return `None`, indistinguishable from a missing row.
pub async fn get_visible(pool: &AnyPool, id: &str, access: Access) -> Result<Option<ItemRecord>> {
    let sql = format!(
        "SELECT {ITEM_COLUMNS} FROM items WHERE id = ? AND {}",
        access.item_clause("", false)
    );
    let row = crate::db::query_as::<ItemRecord>(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

/// Record the upstream verification verdict (`verified|mismatch|not_published|not_checked`).
pub async fn set_origin_verified(pool: &AnyPool, id: &str, verdict: &str) -> Result<()> {
    let result = crate::db::query(
        "UPDATE items SET origin_verified = ?, updated_at = ? WHERE id = ? AND deleted_at IS NULL",
    )
    .bind(verdict)
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;
    if result.rows_affected() == 0 {
        return Err(CoreError::NotFound(format!("item {id}")));
    }
    Ok(())
}

pub async fn set_pinned(pool: &AnyPool, id: &str, pinned: bool) -> Result<()> {
    let result = crate::db::query(
        "UPDATE items SET pinned = ?, updated_at = ? WHERE id = ? AND deleted_at IS NULL",
    )
    .bind(DbBool(pinned))
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;
    if result.rows_affected() == 0 {
        return Err(CoreError::NotFound(format!("item {id}")));
    }
    Ok(())
}

pub async fn soft_delete(pool: &AnyPool, id: &str) -> Result<()> {
    let result = crate::db::query(
        "UPDATE items SET deleted_at = ?, updated_at = ?
         WHERE id = ? AND deleted_at IS NULL",
    )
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

/// Record the signed-in user that created an item. Only the first call sticks:
/// an owner is never silently replaced.
pub async fn set_created_by(pool: &AnyPool, id: &str, user_id: &str) -> Result<()> {
    crate::db::query("UPDATE items SET created_by = ? WHERE id = ? AND created_by IS NULL")
        .bind(user_id)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// The user that created an item, if one was recorded.
pub async fn created_by(pool: &AnyPool, id: &str) -> Result<Option<String>> {
    let owner: Option<Option<String>> =
        crate::db::query_scalar("SELECT created_by FROM items WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    Ok(owner.flatten())
}

/// Patch mutable metadata. `None` leaves a field unchanged.
pub async fn update(
    pool: &AnyPool,
    id: &str,
    title: Option<&str>,
    description: Option<&str>,
    visibility: Option<&str>,
) -> Result<Option<ItemRecord>> {
    let result = crate::db::query(
        "UPDATE items
         SET title = COALESCE(?, title),
             description = COALESCE(?, description),
             visibility = COALESCE(?, visibility),
             updated_at = ?
         WHERE id = ? AND deleted_at IS NULL",
    )
    .bind(title)
    .bind(description)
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

/// Item counts and bytes by origin inside one collection.
pub async fn count_by_origin_in_collection(
    pool: &AnyPool,
    collection_id: &str,
    access: Access,
) -> Result<Vec<OriginStat>> {
    let sql = format!(
        "SELECT i.origin, COUNT(*) AS count, CAST(COALESCE(SUM(i.size_bytes), 0) AS BIGINT) AS bytes
         FROM items i
         JOIN item_collections ic ON ic.item_id = i.id
         WHERE ic.collection_id = ? AND {}
         GROUP BY i.origin ORDER BY count DESC, i.origin ASC",
        access.item_clause("i", true)
    );
    let rows = crate::db::query_as::<OriginStat>(&sql)
        .bind(collection_id)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Cursor-paginated item listing with Phase 2 filters.
pub async fn list(
    pool: &AnyPool,
    filter: &ItemFilter,
    cursor: Option<(i64, String)>,
    limit: i64,
    access: Access,
) -> Result<ItemPage> {
    let limit = limit.clamp(1, 200);
    let mut query = QueryBuilder::new("SELECT ");
    query.push(ITEM_COLUMNS_I);
    query.push(" FROM items i WHERE ");
    query.push(access.item_clause("i", true));

    if let Some(origin) = &filter.origin {
        query.push(" AND i.origin = ").push_bind(origin);
    }
    if let Some(kind) = &filter.media_kind {
        query.push(" AND i.media_kind = ").push_bind(kind);
    }
    if let Some(collection_id) = &filter.collection_id {
        query
            .push(
                " AND EXISTS (SELECT 1 FROM item_collections ic
                   WHERE ic.item_id = i.id AND ic.collection_id = ",
            )
            .push_bind(collection_id)
            .push(")");
    }
    if let Some((namespace, value)) = &filter.tag {
        query
            .push(
                " AND EXISTS (SELECT 1 FROM item_tags it JOIN tags t ON t.id = it.tag_id
                   WHERE it.item_id = i.id AND t.namespace = ",
            )
            .push_bind(namespace)
            .push(" AND t.value = ")
            .push_bind(value)
            .push(")");
    }
    if let Some(from) = filter.from_ms {
        query.push(" AND i.created_at >= ").push_bind(from);
    }
    if let Some(to) = filter.to_ms {
        query.push(" AND i.created_at <= ").push_bind(to);
    }
    if let Some((created_at, id)) = &cursor {
        query
            .push(" AND (i.created_at < ")
            .push_bind(created_at)
            .push(" OR (i.created_at = ")
            .push_bind(created_at)
            .push(" AND i.id < ")
            .push_bind(id)
            .push("))");
    }

    query
        .push(" ORDER BY i.created_at DESC, i.id DESC LIMIT ")
        .push_bind(limit + 1);

    let mut rows = query.build_query_as::<ItemRecord>().fetch_all(pool).await?;
    let has_more = rows.len() as i64 > limit;
    if has_more {
        rows.truncate(limit as usize);
    }
    let next_cursor = if has_more {
        rows.last()
            .map(|item| encode_cursor(item.created_at, &item.id))
    } else {
        None
    };
    Ok(ItemPage {
        items: rows,
        next_cursor,
    })
}

pub async fn list_by_collection(
    pool: &AnyPool,
    collection_id: &str,
    limit: i64,
    offset: i64,
    access: Access,
) -> Result<Vec<ItemRecord>> {
    let sql = format!(
        "SELECT {ITEM_COLUMNS_I}
         FROM items i
         JOIN item_collections ic ON ic.item_id = i.id
         WHERE ic.collection_id = ? AND {}
         ORDER BY i.created_at DESC, i.id DESC LIMIT ? OFFSET ?",
        access.item_clause("i", true)
    );
    let rows = crate::db::query_as::<ItemRecord>(&sql)
        .bind(collection_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Earliest public item datestamp, for `Identify`.
pub async fn oai_earliest(pool: &AnyPool) -> Result<Option<i64>> {
    let sql = format!(
        "SELECT MIN(created_at) FROM items WHERE {}",
        Access::PUBLIC.item_clause("", true)
    );
    Ok(crate::db::query_scalar::<Option<i64>>(&sql)
        .fetch_one(pool)
        .await?)
}

/// OAI-PMH visibility: public, live and not under embargo, never unlisted.
pub async fn oai_count(
    pool: &AnyPool,
    from_ms: Option<i64>,
    until_ms: Option<i64>,
    collection_id: Option<&str>,
) -> Result<i64> {
    let mut query = QueryBuilder::new("SELECT COUNT(*) FROM items i WHERE ");
    query.push(Access::PUBLIC.item_clause("i", true));
    if let Some(from) = from_ms {
        query.push(" AND i.created_at >= ").push_bind(from);
    }
    if let Some(until) = until_ms {
        query.push(" AND i.created_at <= ").push_bind(until);
    }
    if let Some(collection_id) = collection_id {
        query
            .push(
                " AND EXISTS (SELECT 1 FROM item_collections ic
                   WHERE ic.item_id = i.id AND ic.collection_id = ",
            )
            .push_bind(collection_id)
            .push(")");
    }
    let count: i64 = query.build_query_scalar().fetch_one(pool).await?;
    Ok(count)
}

/// One OAI page ordered oldest first. `cursor` is the last delivered
/// `(created_at, id)` so a resumed token cannot duplicate or skip rows.
pub async fn oai_page(
    pool: &AnyPool,
    from_ms: Option<i64>,
    until_ms: Option<i64>,
    collection_id: Option<&str>,
    cursor: Option<(i64, String)>,
    limit: i64,
) -> Result<Vec<ItemRecord>> {
    let limit = limit.clamp(1, 100);
    let mut query = QueryBuilder::new("SELECT ");
    query.push(ITEM_COLUMNS_I);
    query.push(" FROM items i WHERE ");
    query.push(Access::PUBLIC.item_clause("i", true));
    if let Some(from) = from_ms {
        query.push(" AND i.created_at >= ").push_bind(from);
    }
    if let Some(until) = until_ms {
        query.push(" AND i.created_at <= ").push_bind(until);
    }
    if let Some(collection_id) = collection_id {
        query
            .push(
                " AND EXISTS (SELECT 1 FROM item_collections ic
                   WHERE ic.item_id = i.id AND ic.collection_id = ",
            )
            .push_bind(collection_id)
            .push(")");
    }
    if let Some((created_at, id)) = cursor {
        query
            .push(" AND (i.created_at > ")
            .push_bind(created_at)
            .push(" OR (i.created_at = ")
            .push_bind(created_at)
            .push(" AND i.id > ")
            .push_bind(id)
            .push("))");
    }
    query
        .push(" ORDER BY i.created_at ASC, i.id ASC LIMIT ")
        .push_bind(limit);
    Ok(query.build_query_as::<ItemRecord>().fetch_all(pool).await?)
}

/// Fetch one item under the OAI public rule (no unlisted/private/embargoed).
pub async fn oai_get(pool: &AnyPool, id: &str) -> Result<Option<ItemRecord>> {
    let sql = format!(
        "SELECT {ITEM_COLUMNS} FROM items WHERE id = ? AND {}",
        Access::PUBLIC.item_clause("", true)
    );
    Ok(crate::db::query_as::<ItemRecord>(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?)
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct OriginStat {
    pub origin: String,
    pub count: i64,
    pub bytes: i64,
}

/// Item counts and stored bytes grouped by origin.
pub async fn count_by_origin(pool: &AnyPool) -> Result<Vec<OriginStat>> {
    let rows = crate::db::query_as::<OriginStat>(
        "SELECT origin, COUNT(*) AS count, CAST(COALESCE(SUM(size_bytes), 0) AS BIGINT) AS bytes
         FROM items WHERE deleted_at IS NULL
         GROUP BY origin ORDER BY count DESC, origin ASC",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Item counts and bytes by origin among items the caller may list.
pub async fn count_by_origin_visible(pool: &AnyPool, access: Access) -> Result<Vec<OriginStat>> {
    let sql = format!(
        "SELECT origin, COUNT(*) AS count, CAST(COALESCE(SUM(size_bytes), 0) AS BIGINT) AS bytes
         FROM items WHERE {}
         GROUP BY origin ORDER BY count DESC, origin ASC",
        access.item_clause("", true)
    );
    let rows = crate::db::query_as::<OriginStat>(&sql)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn count(pool: &AnyPool) -> Result<i64> {
    count_visible(pool, Access::PRIVILEGED).await
}

/// Number of items the caller may list.
pub async fn count_visible(pool: &AnyPool, access: Access) -> Result<i64> {
    let sql = format!(
        "SELECT COUNT(*) FROM items WHERE {}",
        access.item_clause("", true)
    );
    let count: i64 = crate::db::query_scalar(&sql).fetch_one(pool).await?;
    Ok(count)
}

/// Live items sharing a blob that the caller may read by ID.
pub async fn find_by_blob_visible(
    pool: &AnyPool,
    blake3_hex: &str,
    access: Access,
) -> Result<Vec<ItemRecord>> {
    let sql = format!(
        "SELECT {ITEM_COLUMNS} FROM items
         WHERE primary_blob_hash = ? AND {}
         ORDER BY created_at DESC",
        access.item_clause("", true)
    );
    let rows = crate::db::query_as::<ItemRecord>(&sql)
        .bind(blake3_hex)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Related items: same content hash, same SHA-256, or same lowercased title
/// and size. Only rows the caller may list are returned.
pub async fn find_related_visible(
    pool: &AnyPool,
    item_id: &str,
    title: &str,
    size_bytes: Option<i64>,
    blake3_hex: Option<&str>,
    sha256_hex: Option<&str>,
    access: Access,
) -> Result<Vec<ItemRecord>> {
    let sql = format!(
        "SELECT {ITEM_COLUMNS_I} FROM items i
         LEFT JOIN blobs b ON b.blake3_hex = i.primary_blob_hash
         WHERE i.deleted_at IS NULL AND i.id <> ?
           AND (
                i.primary_blob_hash = ?
                OR (i.size_bytes = ? AND lower(i.title) = lower(?))
                OR (b.sha256_hex IS NOT NULL AND b.sha256_hex = ?)
           )
           AND {}
         ORDER BY i.created_at DESC, i.id DESC LIMIT 24",
        access.item_clause("i", true)
    );
    let rows = crate::db::query_as::<ItemRecord>(&sql)
        .bind(item_id)
        .bind(blake3_hex)
        .bind(size_bytes)
        .bind(title)
        .bind(sha256_hex)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn find_by_blob(pool: &AnyPool, blake3_hex: &str) -> Result<Vec<ItemRecord>> {
    let sql = format!(
        "SELECT {ITEM_COLUMNS} FROM items
         WHERE primary_blob_hash = ? AND deleted_at IS NULL
         ORDER BY created_at DESC"
    );
    let rows = crate::db::query_as::<ItemRecord>(&sql)
        .bind(blake3_hex)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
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
    pool: &AnyPool,
    item_id: &str,
    algorithm: &str,
    expected: Option<&str>,
    actual: Option<&str>,
    verdict: &str,
    source_url: Option<&str>,
) -> Result<()> {
    crate::db::query(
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

pub async fn origin_checks(pool: &AnyPool, item_id: &str) -> Result<Vec<OriginCheckRecord>> {
    let rows = crate::db::query_as::<OriginCheckRecord>(
        "SELECT id, item_id, algorithm, expected, actual, verdict, source_url, checked_at
         FROM origin_checks WHERE item_id = ? ORDER BY algorithm",
    )
    .bind(item_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn upsert_derivative(
    pool: &AnyPool,
    item_id: &str,
    kind: &str,
    params_json: &str,
    blob_hash: Option<&str>,
) -> Result<()> {
    crate::db::query(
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_round_trip_and_validation() {
        let cursor = encode_cursor(1_700_000_000_000, "01ARZ3NDEKTSV4RRFFQ69G5FAV");
        let (created, id) = decode_cursor(&cursor).expect("cursor");
        assert_eq!(created, 1_700_000_000_000);
        assert_eq!(id, "01ARZ3NDEKTSV4RRFFQ69G5FAV");
        assert!(decode_cursor("nope").is_err());
        assert!(decode_cursor("x:y").is_err());
    }
}
