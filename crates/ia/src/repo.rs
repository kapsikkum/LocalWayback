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
    if let Some(item_id) = capture.warc_item_id.as_deref() {
        localwayback_core::db::query(
            "UPDATE web_captures
             SET warc_item_id = ?, warc_blob_hash = ?, source_ref = ?,
                 provenance_json = ?, updated_at = ?
             WHERE id = ? AND warc_blob_hash = ?
               AND (warc_item_id IS NULL OR warc_item_id <> ?)",
        )
        .bind(item_id)
        .bind(&capture.warc_blob_hash)
        .bind(&capture.source_ref)
        .bind(&capture.provenance_json)
        .bind(now)
        .bind(&existing)
        .bind(&capture.warc_blob_hash)
        .bind(item_id)
        .execute(pool)
        .await?;
    }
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

/// First and last timestamp for any of the lookup keys, oldest-first order.
pub async fn timestamp_bounds_for_keys(
    pool: &AnyPool,
    keys: &[String],
) -> Result<Option<(String, String)>> {
    if keys.is_empty() {
        return Ok(None);
    }
    let mut builder: QueryBuilder<'_> = QueryBuilder::new(
        "SELECT MIN(timestamp_14), MAX(timestamp_14) FROM web_captures WHERE url_key IN (",
    );
    {
        let mut separated = builder.separated(", ");
        for key in keys {
            separated.push_bind(key);
        }
    }
    builder.push(")");
    let (first, last): (Option<String>, Option<String>) =
        builder.build_query_as().fetch_one(pool).await?;
    Ok(match (first, last) {
        (Some(first), Some(last)) => Some((first, last)),
        _ => None,
    })
}

/// Newest capture with a stored payload for any of the lookup keys.
pub async fn latest_with_payload_for_keys(
    pool: &AnyPool,
    keys: &[String],
) -> Result<Option<CaptureRecord>> {
    if keys.is_empty() {
        return Ok(None);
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
    builder.push(
        ") AND (payload_present = 1 OR warc_blob_hash IS NOT NULL) ORDER BY timestamp_14 DESC LIMIT 1",
    );
    Ok(builder
        .build_query_as::<CaptureRecord>()
        .fetch_optional(pool)
        .await?)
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
    let sql = format!(
        "SELECT {CAPTURE_COLUMNS} FROM web_captures
         ORDER BY timestamp_14 DESC, created_at DESC LIMIT ?"
    );
    Ok(localwayback_core::db::query_as::<CaptureRecord>(&sql)
        .bind(limit.max(1))
        .fetch_all(pool)
        .await?)
}

/// The newest captures of pages, not of the pictures, styles and scripts that
/// came with them. An archive that holds no page at all lists everything.
pub async fn list_recent_pages(pool: &AnyPool, limit: i64) -> Result<Vec<CaptureRecord>> {
    let sql = format!(
        "SELECT {CAPTURE_COLUMNS} FROM web_captures
         WHERE payload_present = 1
           AND (mime LIKE 'text/html%' OR mime LIKE 'application/xhtml%'
                OR mime LIKE 'application/pdf%')
           AND (status IS NULL OR status < 300 OR status >= 400)
         ORDER BY timestamp_14 DESC, id DESC LIMIT ?"
    );
    let rows = localwayback_core::db::query_as::<CaptureRecord>(&sql)
        .bind(limit.max(1))
        .fetch_all(pool)
        .await?;
    if rows.is_empty() {
        return list_recent(pool, limit).await;
    }
    Ok(rows)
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

/// HTTP status class used by the Wayback status filter chips.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusBand {
    Success,
    Redirect,
    Error,
}

impl StatusBand {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "2xx" => Some(Self::Success),
            "3xx" => Some(Self::Redirect),
            "4xx" | "5xx" | "4xx-5xx" | "error" | "errors" => Some(Self::Error),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "2xx",
            Self::Redirect => "3xx",
            Self::Error => "4xx-5xx",
        }
    }

    pub fn bounds(self) -> (i64, i64) {
        match self {
            Self::Success => (200, 300),
            Self::Redirect => (300, 400),
            Self::Error => (400, 600),
        }
    }
}

/// One host in the `/web` Sites listing, grouped by the SURT host portion.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct SiteSummary {
    pub host_key: String,
    pub captures: i64,
    pub urls: i64,
    pub first_ts: String,
    pub last_ts: String,
}

/// One URL group shown on a Wayback site/prefix page.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct SiteUrlRecord {
    pub url_key: String,
    pub original_url: String,
    pub captures: i64,
    pub first_ts: String,
    pub last_ts: String,
    pub last_status: Option<i64>,
}

fn host_key_expr() -> &'static str {
    if localwayback_core::db::is_postgres() {
        "split_part(url_key, ')', 1)"
    } else {
        "substr(url_key, 1, instr(url_key, ')') - 1)"
    }
}

fn url_key_col() -> &'static str {
    if localwayback_core::db::is_postgres() {
        "url_key COLLATE \"C\""
    } else {
        "url_key"
    }
}

fn push_status_band(builder: &mut QueryBuilder<'_>, band: Option<StatusBand>) {
    push_status_band_on(builder, "status", band);
}

fn push_status_band_on(builder: &mut QueryBuilder<'_>, column: &str, band: Option<StatusBand>) {
    if let Some(band) = band {
        let (low, high) = band.bounds();
        builder.push(format!(" AND {column} >= "));
        builder.push_bind(low);
        builder.push(format!(" AND {column} < "));
        builder.push_bind(high);
    }
}

fn push_key_ranges<'a>(builder: &mut QueryBuilder<'a>, ranges: &'a [(String, String)]) {
    builder.push(" (");
    if ranges.is_empty() {
        builder.push("1 = 0");
    } else {
        let column = url_key_col();
        for (index, (low, high)) in ranges.iter().enumerate() {
            if index > 0 {
                builder.push(" OR ");
            }
            builder.push(format!("({column} >= "));
            builder.push_bind(low);
            builder.push(format!(" AND {column} < "));
            builder.push_bind(high);
            builder.push(")");
        }
    }
    builder.push(")");
}

/// One query over every captured host for the landing page; the caller
/// paginates in memory and caches the aggregate briefly.
pub async fn list_all_sites(pool: &AnyPool) -> Result<Vec<SiteSummary>> {
    let host_expr = host_key_expr();
    let order = if localwayback_core::db::is_postgres() {
        format!("ORDER BY captures DESC, {host_expr} COLLATE \"C\" ASC")
    } else {
        "ORDER BY captures DESC, host_key ASC".to_string()
    };
    let sql = format!(
        "SELECT {host_expr} AS host_key, COUNT(*) AS captures,
                COUNT(DISTINCT url_key) AS urls,
                MIN(timestamp_14) AS first_ts, MAX(timestamp_14) AS last_ts
         FROM web_captures
         GROUP BY {host_expr}
         {order}"
    );
    Ok(localwayback_core::db::query_as::<SiteSummary>(&sql)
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
    let (low, high) = crate::canonical::prefix_range(url_key_prefix);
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

pub async fn list_sites(pool: &AnyPool, limit: i64, offset: i64) -> Result<Vec<SiteSummary>> {
    let sites = list_all_sites(pool).await?;
    let skip = usize::try_from(offset.max(0)).unwrap_or(usize::MAX);
    let take = usize::try_from(limit.max(1)).unwrap_or(usize::MAX);
    Ok(sites.into_iter().skip(skip).take(take).collect())
}

pub async fn count_sites(pool: &AnyPool) -> Result<i64> {
    let host_expr = host_key_expr();
    let sql = format!("SELECT COUNT(DISTINCT {host_expr}) FROM web_captures");
    Ok(localwayback_core::db::query_scalar::<i64>(&sql)
        .fetch_one(pool)
        .await?)
}

pub async fn list_site_urls(
    pool: &AnyPool,
    ranges: &[(String, String)],
    status: Option<StatusBand>,
    limit: i64,
    offset: i64,
) -> Result<Vec<SiteUrlRecord>> {
    let mut builder: QueryBuilder<'_> = QueryBuilder::new(
        "WITH grouped AS (
             SELECT url_key, COUNT(*) AS captures,
                    MIN(timestamp_14) AS first_ts, MAX(timestamp_14) AS last_ts
             FROM web_captures WHERE ",
    );
    push_key_ranges(&mut builder, ranges);
    push_status_band(&mut builder, status);
    builder.push(format!(
        " GROUP BY url_key
          ORDER BY last_ts DESC, {} ASC
          LIMIT ",
        url_key_col()
    ));
    builder.push_bind(limit.max(1));
    builder.push(" OFFSET ");
    builder.push_bind(offset.max(0));
    builder.push(
        ")
         SELECT g.url_key AS url_key,
                g.captures AS captures,
                g.first_ts AS first_ts,
                g.last_ts AS last_ts,
                (SELECT c.original_url FROM web_captures c
                 WHERE c.url_key = g.url_key",
    );
    push_status_band_on(&mut builder, "c.status", status);
    builder.push(
        " ORDER BY c.timestamp_14 DESC LIMIT 1) AS original_url,
                (SELECT c.status FROM web_captures c
                 WHERE c.url_key = g.url_key",
    );
    push_status_band_on(&mut builder, "c.status", status);
    builder.push(
        " ORDER BY c.timestamp_14 DESC LIMIT 1) AS last_status
         FROM grouped g
         ORDER BY g.last_ts DESC, ",
    );
    if localwayback_core::db::is_postgres() {
        builder.push("g.url_key COLLATE \"C\" ASC");
    } else {
        builder.push("g.url_key ASC");
    }
    Ok(builder
        .build_query_as::<SiteUrlRecord>()
        .fetch_all(pool)
        .await?)
}

pub async fn count_site_urls(
    pool: &AnyPool,
    ranges: &[(String, String)],
    status: Option<StatusBand>,
) -> Result<i64> {
    let mut builder: QueryBuilder<'_> = QueryBuilder::new(
        "SELECT COUNT(*) FROM (
             SELECT 1 FROM web_captures WHERE ",
    );
    push_key_ranges(&mut builder, ranges);
    push_status_band(&mut builder, status);
    builder.push(" GROUP BY url_key) grouped");
    Ok(builder.build_query_scalar::<i64>().fetch_one(pool).await?)
}

pub async fn list_for_keys_band(
    pool: &AnyPool,
    keys: &[String],
    status: Option<StatusBand>,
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
    builder.push(")");
    push_status_band(&mut builder, status);
    builder.push(" ORDER BY timestamp_14 ASC LIMIT ");
    builder.push_bind(limit.max(1));
    Ok(builder
        .build_query_as::<CaptureRecord>()
        .fetch_all(pool)
        .await?)
}

pub async fn count_for_keys_band(
    pool: &AnyPool,
    keys: &[String],
    status: Option<StatusBand>,
) -> Result<i64> {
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
    push_status_band(&mut builder, status);
    Ok(builder.build_query_scalar::<i64>().fetch_one(pool).await?)
}

pub async fn counts_by_year_band(
    pool: &AnyPool,
    keys: &[String],
    status: Option<StatusBand>,
) -> Result<Vec<(String, i64)>> {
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
    builder.push(")");
    push_status_band(&mut builder, status);
    builder.push(" GROUP BY year ORDER BY year");
    let rows: Vec<(String, i64)> = builder.build_query_as().fetch_all(pool).await?;
    Ok(rows)
}

pub async fn counts_by_month(
    pool: &AnyPool,
    keys: &[String],
    year: &str,
    status: Option<StatusBand>,
) -> Result<Vec<(String, i64)>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let mut builder: QueryBuilder<'_> = QueryBuilder::new(
        "SELECT substr(timestamp_14, 5, 2) AS month, COUNT(*) AS count
         FROM web_captures WHERE url_key IN (",
    );
    {
        let mut separated = builder.separated(", ");
        for key in keys {
            separated.push_bind(key);
        }
    }
    builder.push(") AND substr(timestamp_14, 1, 4) = ");
    builder.push_bind(year);
    push_status_band(&mut builder, status);
    builder.push(" GROUP BY month ORDER BY month");
    let rows: Vec<(String, i64)> = builder.build_query_as().fetch_all(pool).await?;
    Ok(rows)
}

pub async fn counts_by_day(
    pool: &AnyPool,
    keys: &[String],
    year: &str,
    status: Option<StatusBand>,
) -> Result<Vec<(String, i64)>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let mut builder: QueryBuilder<'_> = QueryBuilder::new(
        "SELECT substr(timestamp_14, 1, 8) AS day, COUNT(*) AS count
         FROM web_captures WHERE url_key IN (",
    );
    {
        let mut separated = builder.separated(", ");
        for key in keys {
            separated.push_bind(key);
        }
    }
    builder.push(") AND substr(timestamp_14, 1, 4) = ");
    builder.push_bind(year);
    push_status_band(&mut builder, status);
    builder.push(" GROUP BY day ORDER BY day");
    let rows: Vec<(String, i64)> = builder.build_query_as().fetch_all(pool).await?;
    Ok(rows)
}

pub async fn list_for_day(
    pool: &AnyPool,
    keys: &[String],
    day: &str,
    status: Option<StatusBand>,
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
    builder.push(") AND substr(timestamp_14, 1, 8) = ");
    builder.push_bind(day);
    push_status_band(&mut builder, status);
    builder.push(" ORDER BY timestamp_14 ASC LIMIT ");
    builder.push_bind(limit.max(1));
    Ok(builder
        .build_query_as::<CaptureRecord>()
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
             updated_at = excluded.updated_at
         WHERE warc_imports.item_id = excluded.item_id
            OR NOT EXISTS (
                SELECT 1 FROM items
                WHERE items.id = warc_imports.item_id AND items.deleted_at IS NULL
            )",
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
