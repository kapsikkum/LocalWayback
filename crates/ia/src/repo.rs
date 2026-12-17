//! Repository access for the capture index and IA idempotency ledgers.

use localwayback_core::db::QueryBuilder;
use serde::Serialize;
use sqlx::AnyPool;

use localwayback_core::error::Result;
use localwayback_core::ids::{new_id, now_ms};

use crate::canonical;
use localwayback_core::db::DbBool;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct CaptureRecord {
    pub id: String,
    pub original_url: String,
    pub url_key: String,
    pub timestamp_14: String,
    pub captured_at: Option<i64>,
    pub status: Option<i64>,
    pub mime: Option<String>,
    pub digest: Option<String>,
    pub warc_item_id: Option<String>,
    pub warc_blob_hash: Option<String>,
    pub warc_offset: Option<i64>,
    pub warc_length: Option<i64>,
    pub record_type: Option<String>,
    pub source_type: String,
    pub origin: String,
    pub payload_present: DbBool,
    pub payload_blob_hash: Option<String>,
    pub payload_size: Option<i64>,
    pub source_ref: Option<String>,
    pub provenance_json: Option<String>,
    pub thumb_blob_hash: Option<String>,
    pub title: Option<String>,
    pub thumb_checked_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

const CAPTURE_COLUMNS: &str = "id, original_url, url_key, timestamp_14, captured_at, status, mime,
     digest, warc_item_id, warc_blob_hash, warc_offset, warc_length, record_type, source_type,
     origin, payload_present, payload_blob_hash, payload_size, source_ref, provenance_json,
     thumb_blob_hash, title, thumb_checked_at, created_at, updated_at";

#[derive(Debug, Clone)]
pub struct NewCapture {
    pub original_url: String,
    pub timestamp_14: String,
    pub captured_at: Option<i64>,
    pub status: Option<i64>,
    pub mime: Option<String>,
    pub digest: Option<String>,
    pub warc_item_id: Option<String>,
    pub warc_blob_hash: Option<String>,
    pub warc_offset: Option<i64>,
    pub warc_length: Option<i64>,
    pub record_type: Option<String>,
    pub source_type: String,
    pub origin: String,
    pub payload_present: DbBool,
    pub payload_blob_hash: Option<String>,
    pub payload_size: Option<i64>,
    pub source_ref: Option<String>,
    pub provenance_json: Option<String>,
}

impl NewCapture {
    pub fn new(
        original_url: impl Into<String>,
        timestamp_14: impl Into<String>,
        source_type: impl Into<String>,
        origin: impl Into<String>,
    ) -> Self {
        let original_url = original_url.into();
        Self {
            original_url,
            timestamp_14: timestamp_14.into(),
            captured_at: None,
            status: None,
            mime: None,
            digest: None,
            warc_item_id: None,
            warc_blob_hash: None,
            warc_offset: None,
            warc_length: None,
            record_type: None,
            source_type: source_type.into(),
            origin: origin.into(),
            payload_present: localwayback_core::db::DbBool(false),
            payload_blob_hash: None,
            payload_size: None,
            source_ref: None,
            provenance_json: None,
        }
    }
}

impl CaptureRecord {
    pub fn url_key(&self) -> &str {
        &self.url_key
    }

    pub fn display_timestamp(&self) -> String {
        crate::model::display_timestamp(&self.timestamp_14)
    }

    pub fn year(&self) -> String {
        crate::model::year_of(&self.timestamp_14)
    }
}

/// Insert a capture row. Returns `(id, inserted)`, where `inserted` is false for
/// an idempotent replay of the same `(url_key, timestamp_14, digest)`.
pub async fn insert_capture(pool: &AnyPool, capture: &NewCapture) -> Result<(String, bool)> {
    let Some(url_key) = canonical::url_key(&capture.original_url) else {
        return Err(localwayback_core::CoreError::InvalidInput(format!(
            "cannot canonicalise URL {}",
            capture.original_url
        )));
    };
    let id = new_id();
    let now = now_ms();
    let digest = capture.digest.clone().unwrap_or_default();
    let result = localwayback_core::db::query(
        "INSERT INTO web_captures
             (id, original_url, url_key, timestamp_14, captured_at, status, mime, digest,
              warc_item_id, warc_blob_hash, warc_offset, warc_length, record_type, source_type,
              origin, payload_present, payload_blob_hash, payload_size, source_ref,
              provenance_json, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (url_key, timestamp_14, digest) DO NOTHING",
    )
    .bind(&id)
    .bind(&capture.original_url)
    .bind(&url_key)
    .bind(&capture.timestamp_14)
    .bind(capture.captured_at)
    .bind(capture.status)
    .bind(&capture.mime)
    .bind(&digest)
    .bind(&capture.warc_item_id)
    .bind(&capture.warc_blob_hash)
    .bind(capture.warc_offset)
    .bind(capture.warc_length)
    .bind(&capture.record_type)
    .bind(&capture.source_type)
    .bind(&capture.origin)
    .bind(capture.payload_present)
    .bind(&capture.payload_blob_hash)
    .bind(capture.payload_size)
    .bind(&capture.source_ref)
    .bind(&capture.provenance_json)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;
    let inserted = result.rows_affected() == 1;
    if inserted {
        return Ok((id, true));
    }
    let existing: String = localwayback_core::db::query_scalar(
        "SELECT id FROM web_captures
         WHERE url_key = ? AND timestamp_14 = ? AND digest = ?",
    )
    .bind(&url_key)
    .bind(&capture.timestamp_14)
    .bind(&digest)
    .fetch_one(pool)
    .await?;
    Ok((existing, false))
}

pub async fn get(pool: &AnyPool, id: &str) -> Result<Option<CaptureRecord>> {
    let sql = format!("SELECT {CAPTURE_COLUMNS} FROM web_captures WHERE id = ?");
    Ok(localwayback_core::db::query_as::<CaptureRecord>(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?)
}

pub async fn set_payload(
    pool: &AnyPool,
    id: &str,
    payload_blob_hash: &str,
    payload_size: u64,
    mime: Option<&str>,
) -> Result<()> {
    localwayback_core::db::query(
        "UPDATE web_captures
         SET payload_present = 1, payload_blob_hash = ?, payload_size = ?,
             mime = COALESCE(?, mime), updated_at = ?
         WHERE id = ?",
    )
    .bind(payload_blob_hash)
    .bind(i64::try_from(payload_size).unwrap_or(i64::MAX))
    .bind(mime)
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn mark_payload_missing(pool: &AnyPool, id: &str, reason: &str) -> Result<()> {
    let provenance = serde_json::json!({ "payload_error": reason }).to_string();
    localwayback_core::db::query(
        "UPDATE web_captures SET payload_present = 0, provenance_json = ?, updated_at = ?
         WHERE id = ?",
    )
    .bind(provenance)
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Captures for any of the lookup key variants, oldest first.
pub async fn list_for_keys(
    pool: &AnyPool,
    keys: &[String],
    limit: i64,
) -> Result<Vec<CaptureRecord>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let mut builder: QueryBuilder<'_> = QueryBuilder::new(format!(
        "SELECT {CAPTURE_COLUMNS} FROM web_captures WHERE url_key IN ("
    ));
    {
        let mut separated = builder.separated(", ");
        for key in keys {
            separated.push_bind(key);
        }
    }
    builder.push(") ORDER BY timestamp_14 ASC LIMIT ");
    builder.push_bind(limit.max(1));
    Ok(builder
        .build_query_as::<CaptureRecord>()
        .fetch_all(pool)
        .await?)
}

pub async fn count_for_keys(pool: &AnyPool, keys: &[String]) -> Result<i64> {
    if keys.is_empty() {
        return Ok(0);
    }
    let mut builder: QueryBuilder<'_> =
        QueryBuilder::new("SELECT COUNT(*) FROM web_captures WHERE url_key IN (");
    {
        let mut separated = builder.separated(", ");
        for key in keys {
            separated.push_bind(key);
        }
    }
    builder.push(")");
    Ok(builder.build_query_scalar::<i64>().fetch_one(pool).await?)
}

pub async fn counts_by_year(pool: &AnyPool, keys: &[String]) -> Result<Vec<(String, i64)>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let mut builder: QueryBuilder<'_> = QueryBuilder::new(
        "SELECT substr(timestamp_14, 1, 4) AS year, COUNT(*) AS count
         FROM web_captures WHERE url_key IN (",
    );
    {
        let mut separated = builder.separated(", ");
        for key in keys {
            separated.push_bind(key);
        }
    }
    builder.push(") GROUP BY year ORDER BY year");
    let rows: Vec<(String, i64)> = builder.build_query_as().fetch_all(pool).await?;
    Ok(rows)
}

/// Nearest capture at or before `timestamp_14`, falling back to the first
/// capture after it. This is the Memento-style resolution rule.
pub async fn nearest(
    pool: &AnyPool,
    keys: &[String],
    timestamp_14: &str,
) -> Result<Option<CaptureRecord>> {
    if keys.is_empty() {
        return Ok(None);
    }
    let before = list_direction(pool, keys, timestamp_14, "DESC", "<=").await?;
    if before.is_some() {
        return Ok(before);
    }
    list_direction(pool, keys, timestamp_14, "ASC", ">").await
}

async fn list_direction(
    pool: &AnyPool,
    keys: &[String],
    timestamp_14: &str,
    direction: &str,
    comparison: &str,
) -> Result<Option<CaptureRecord>> {
    let mut builder: QueryBuilder<'_> = QueryBuilder::new(format!(
        "SELECT {CAPTURE_COLUMNS} FROM web_captures WHERE url_key IN ("
    ));
    {
        let mut separated = builder.separated(", ");
        for key in keys {
            separated.push_bind(key);
        }
    }
    builder.push(format!(") AND timestamp_14 {comparison} "));
    builder.push_bind(timestamp_14);
    builder.push(format!(" ORDER BY timestamp_14 {direction} LIMIT 1"));
    Ok(builder
        .build_query_as::<CaptureRecord>()
        .fetch_optional(pool)
        .await?)
}

pub async fn count_with_payload_for_keys(pool: &AnyPool, keys: &[String]) -> Result<i64> {
    if keys.is_empty() {
        return Ok(0);
    }
    let mut builder: QueryBuilder<'_> = QueryBuilder::new(
        "SELECT COUNT(*) FROM web_captures WHERE (payload_present = 1 OR warc_blob_hash IS NOT NULL) AND url_key IN (",
    );
    {
        let mut separated = builder.separated(", ");
        for key in keys {
            separated.push_bind(key);
        }
    }
    builder.push(")");
    Ok(builder.build_query_scalar::<i64>().fetch_one(pool).await?)
}

pub async fn count(pool: &AnyPool) -> Result<i64> {
    Ok(
        localwayback_core::db::query_scalar::<i64>("SELECT COUNT(*) FROM web_captures")
            .fetch_one(pool)
            .await?,
    )
}

pub async fn count_with_payload(pool: &AnyPool) -> Result<i64> {
    Ok(localwayback_core::db::query_scalar::<i64>(
        "SELECT COUNT(*) FROM web_captures WHERE payload_present = 1 OR warc_blob_hash IS NOT NULL",
    )
    .fetch_one(pool)
    .await?)
}

pub async fn list_recent(pool: &AnyPool, limit: i64) -> Result<Vec<CaptureRecord>> {
    let sql =
        format!("SELECT {CAPTURE_COLUMNS} FROM web_captures ORDER BY created_at DESC LIMIT ?");
    Ok(localwayback_core::db::query_as::<CaptureRecord>(&sql)
        .bind(limit.max(1))
        .fetch_all(pool)
        .await?)
}

/// Newest captures with a stored payload, for the home "Recent captures" strip.
pub async fn list_newest(pool: &AnyPool, limit: i64) -> Result<Vec<CaptureRecord>> {
    let sql = format!(
        "SELECT {CAPTURE_COLUMNS} FROM web_captures
         WHERE payload_present = 1
         ORDER BY timestamp_14 DESC LIMIT ?"
    );
    Ok(localwayback_core::db::query_as::<CaptureRecord>(&sql)
        .bind(limit.max(1))
        .fetch_all(pool)
        .await?)
}

/// Store the parsed title and/or thumbnail key for a capture. `None` leaves an
/// existing value untouched.
pub async fn set_capture_thumbnail(
    pool: &AnyPool,
    id: &str,
    title: Option<&str>,
    thumb_blob_hash: Option<&str>,
) -> Result<()> {
    localwayback_core::db::query(
        "UPDATE web_captures
         SET title = COALESCE(?, title), thumb_blob_hash = COALESCE(?, thumb_blob_hash),
             updated_at = ?
         WHERE id = ?",
    )
    .bind(title)
    .bind(thumb_blob_hash)
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Mark a capture as tried by a thumbnail pass, even when no image matched.
pub async fn mark_capture_thumb_checked(pool: &AnyPool, id: &str) -> Result<()> {
    let now = now_ms();
    localwayback_core::db::query(
        "UPDATE web_captures SET thumb_checked_at = ?, updated_at = ? WHERE id = ?",
    )
    .bind(now)
    .bind(now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Clear the tried marker so a later retry pass visits this capture again.
pub async fn clear_capture_thumb_checked(pool: &AnyPool, id: &str) -> Result<()> {
    localwayback_core::db::query(
        "UPDATE web_captures SET thumb_checked_at = NULL, updated_at = ? WHERE id = ?",
    )
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// HTML captures with a stored payload that have never been tried, ordered by
/// id for stable cursor paging.
pub async fn list_thumb_candidates(
    pool: &AnyPool,
    after: Option<&str>,
    limit: i64,
) -> Result<Vec<CaptureRecord>> {
    let limit = limit.clamp(1, 500);
    let rows = if let Some(after) = after.filter(|value| !value.is_empty()) {
        let sql = format!(
            "SELECT {CAPTURE_COLUMNS} FROM web_captures
             WHERE thumb_checked_at IS NULL
               AND thumb_blob_hash IS NULL
               AND (payload_present = 1 OR warc_blob_hash IS NOT NULL)
               AND (LOWER(mime) LIKE 'text/html%' OR LOWER(mime) LIKE 'application/xhtml%')
               AND id > ?
             ORDER BY id ASC LIMIT ?"
        );
        localwayback_core::db::query_as::<CaptureRecord>(&sql)
            .bind(after)
            .bind(limit)
            .fetch_all(pool)
            .await?
    } else {
        let sql = format!(
            "SELECT {CAPTURE_COLUMNS} FROM web_captures
             WHERE thumb_checked_at IS NULL
               AND thumb_blob_hash IS NULL
               AND (payload_present = 1 OR warc_blob_hash IS NOT NULL)
               AND (LOWER(mime) LIKE 'text/html%' OR LOWER(mime) LIKE 'application/xhtml%')
             ORDER BY id ASC LIMIT ?"
        );
        localwayback_core::db::query_as::<CaptureRecord>(&sql)
            .bind(limit)
            .fetch_all(pool)
            .await?
    };
    Ok(rows)
}

/// HTML captures without a thumbnail whose source_ref belongs to one WARC or
/// crawl run, for post-import retries after image resources are indexed.
pub async fn html_captures_missing_thumb_by_source_ref(
    pool: &AnyPool,
    source_ref: &str,
    limit: i64,
) -> Result<Vec<CaptureRecord>> {
    let sql = format!(
        "SELECT {CAPTURE_COLUMNS} FROM web_captures
         WHERE source_ref = ?
           AND thumb_blob_hash IS NULL
           AND (payload_present = 1 OR warc_blob_hash IS NOT NULL)
           AND (LOWER(mime) LIKE 'text/html%' OR LOWER(mime) LIKE 'application/xhtml%')
         ORDER BY timestamp_14 ASC, id ASC LIMIT ?"
    );
    Ok(localwayback_core::db::query_as::<CaptureRecord>(&sql)
        .bind(source_ref)
        .bind(limit.clamp(1, 1000))
        .fetch_all(pool)
        .await?)
}

/// HTML captures without a thumbnail whose url_key is in the host prefix
/// range and whose last thumbnail pass predates `checked_before_ms`, used when
/// an image resource is indexed for that host.
pub async fn html_captures_missing_thumb_by_url_prefix(
    pool: &AnyPool,
    url_key_prefix: &str,
    checked_before_ms: i64,
    limit: i64,
) -> Result<Vec<CaptureRecord>> {
    let Some((low, high)) = crate::canonical::prefix_range(url_key_prefix) else {
        return Ok(Vec::new());
    };
    let collate = if localwayback_core::db::is_postgres() {
        " COLLATE \"C\""
    } else {
        ""
    };
    let sql = format!(
        "SELECT {CAPTURE_COLUMNS} FROM web_captures
         WHERE url_key{collate} >= ? AND url_key{collate} < ?
           AND thumb_blob_hash IS NULL
           AND thumb_checked_at IS NOT NULL AND thumb_checked_at < ?
           AND (payload_present = 1 OR warc_blob_hash IS NOT NULL)
           AND (LOWER(mime) LIKE 'text/html%' OR LOWER(mime) LIKE 'application/xhtml%')
         ORDER BY timestamp_14 DESC, id DESC LIMIT ?"
    );
    Ok(localwayback_core::db::query_as::<CaptureRecord>(&sql)
        .bind(low)
        .bind(high)
        .bind(checked_before_ms)
        .bind(limit.clamp(1, 1000))
        .fetch_all(pool)
        .await?)
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct IaFileRecord {
    pub id: String,
    pub identifier: String,
    pub filename: String,
    pub checksum: String,
    pub item_id: Option<String>,
    pub status: String,
    pub size_bytes: Option<i64>,
    pub error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

pub async fn ia_file_get(
    pool: &AnyPool,
    identifier: &str,
    filename: &str,
    checksum: &str,
) -> Result<Option<IaFileRecord>> {
    Ok(localwayback_core::db::query_as::<IaFileRecord>(
        "SELECT id, identifier, filename, checksum, item_id, status, size_bytes, error,
                created_at, updated_at
         FROM ia_item_files WHERE identifier = ? AND filename = ? AND checksum = ?",
    )
    .bind(identifier)
    .bind(filename)
    .bind(checksum)
    .fetch_optional(pool)
    .await?)
}

#[allow(clippy::too_many_arguments)]
pub async fn ia_file_upsert(
    pool: &AnyPool,
    identifier: &str,
    filename: &str,
    checksum: &str,
    item_id: Option<&str>,
    status: &str,
    size_bytes: u64,
    error: Option<&str>,
) -> Result<String> {
    let id = new_id();
    let now = now_ms();
    localwayback_core::db::query(
        "INSERT INTO ia_item_files
             (id, identifier, filename, checksum, item_id, status, size_bytes, error,
              created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (identifier, filename, checksum) DO UPDATE SET
             item_id = COALESCE(excluded.item_id, ia_item_files.item_id),
             status = excluded.status,
             size_bytes = excluded.size_bytes,
             error = excluded.error,
             updated_at = excluded.updated_at",
    )
    .bind(&id)
    .bind(identifier)
    .bind(filename)
    .bind(checksum)
    .bind(item_id)
    .bind(status)
    .bind(i64::try_from(size_bytes).unwrap_or(i64::MAX))
    .bind(error)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;
    let id: String = localwayback_core::db::query_scalar(
        "SELECT id FROM ia_item_files
         WHERE identifier = ? AND filename = ? AND checksum = ?",
    )
    .bind(identifier)
    .bind(filename)
    .bind(checksum)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct WarcImportRecord {
    pub id: String,
    pub filename: String,
    pub sha256: String,
    pub blob_hash: Option<String>,
    pub item_id: Option<String>,
    pub records: i64,
    pub responses: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

pub async fn warc_import_get(
    pool: &AnyPool,
    filename: &str,
    sha256: &str,
) -> Result<Option<WarcImportRecord>> {
    Ok(localwayback_core::db::query_as::<WarcImportRecord>(
        "SELECT id, filename, sha256, blob_hash, item_id, records, responses,
                created_at, updated_at
         FROM warc_imports WHERE filename = ? AND sha256 = ?",
    )
    .bind(filename)
    .bind(sha256)
    .fetch_optional(pool)
    .await?)
}

pub async fn warc_import_upsert(
    pool: &AnyPool,
    filename: &str,
    sha256: &str,
    blob_hash: &str,
    item_id: &str,
    records: i64,
    responses: i64,
) -> Result<()> {
    let now = now_ms();
    localwayback_core::db::query(
        "INSERT INTO warc_imports
             (id, filename, sha256, blob_hash, item_id, records, responses,
              created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (filename, sha256) DO UPDATE SET
             blob_hash = excluded.blob_hash,
             item_id = excluded.item_id,
             records = excluded.records,
             responses = excluded.responses,
             updated_at = excluded.updated_at",
    )
    .bind(new_id())
    .bind(filename)
    .bind(sha256)
    .bind(blob_hash)
    .bind(item_id)
    .bind(records)
    .bind(responses)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Raise an operator alert (used for checksum mismatches).
pub async fn alert(
    pool: &AnyPool,
    code: &str,
    message: &str,
    detail: serde_json::Value,
) -> Result<()> {
    localwayback_core::repos::notifications::insert(pool, "error", code, message, Some(&detail))
        .await?;
    Ok(())
}
