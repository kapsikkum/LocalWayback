//! Saved searches and token-gated feeds (§11).
//!
//! A saved search stores the query and the reader filters as JSON, plus an
//! optional SHA-256 digest of a feed token. The raw token is shown once and
//! never logged or stored. Tokens embed the saved-search id so lookup can use
//! the primary key and compare the digest in constant time.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{QueryBuilder, Sqlite, SqlitePool};

use crate::domain::{MediaKind, Origin};
use crate::error::{CoreError, Result};
use crate::ids::{new_id, now_ms};
use crate::repos::collections;
use crate::search::{self, SearchFilter, SearchSort};

/// Longest accepted saved-search name.
pub const MAX_NAME_CHARS: usize = 120;
/// Longest accepted stored query.
pub const MAX_QUERY_CHARS: usize = 512;
/// Entries returned by a feed.
pub const FEED_ENTRY_LIMIT: i64 = 50;

/// Reader filters stored alongside the query text.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedSearchFilters {
    pub origin: Option<String>,
    pub media_kind: Option<String>,
    /// Collection slug or ULID.
    pub collection: Option<String>,
    /// `namespace:value` or a plain tag.
    pub tag: Option<String>,
}

impl SavedSearchFilters {
    /// Trim values and drop empty strings.
    pub fn normalized(self) -> Result<Self> {
        Ok(Self {
            origin: normalize_filter(self.origin, 32)?,
            media_kind: normalize_filter(self.media_kind, 32)?,
            collection: normalize_filter(self.collection, 128)?,
            tag: normalize_filter(self.tag, 256)?,
        })
    }
}

fn normalize_filter(value: Option<String>, max: usize) -> Result<Option<String>> {
    match value {
        None => Ok(None),
        Some(value) => {
            let value = value.trim();
            if value.is_empty() {
                return Ok(None);
            }
            if value.chars().count() > max {
                return Err(CoreError::InvalidInput(format!(
                    "saved search filter is longer than {max} characters"
                )));
            }
            Ok(Some(value.to_string()))
        }
    }
}

/// One saved search. `filters_json` and `feed_token_hash` never leave the API.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct SavedSearchRecord {
    pub id: String,
    pub user_id: Option<String>,
    pub name: String,
    pub query: String,
    #[serde(skip_serializing)]
    pub filters_json: String,
    pub sort: String,
    #[serde(skip_serializing)]
    pub feed_token_hash: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_run_at: Option<i64>,
    pub has_feed_token: bool,
}

const SAVED_COLUMNS: &str = "id, user_id, name, query, filters_json, sort, feed_token_hash,
     created_at, updated_at, last_run_at,
     (feed_token_hash IS NOT NULL) AS has_feed_token";

/// Fields required to create a saved search.
#[derive(Debug, Clone, Default)]
pub struct NewSavedSearch {
    pub name: String,
    pub query: String,
    pub filters: SavedSearchFilters,
    /// `relevance`, `date`, `added` or `size`.
    pub sort: String,
}

/// Optional update. Absent fields keep their current value.
#[derive(Debug, Clone, Default)]
pub struct SavedSearchPatch {
    pub name: Option<String>,
    pub query: Option<String>,
    pub filters: Option<SavedSearchFilters>,
    pub sort: Option<String>,
}

/// A saved search resolved into the live search types.
#[derive(Debug, Clone)]
pub struct ResolvedSavedSearch {
    pub query: String,
    pub filters: SavedSearchFilters,
    pub filter: SearchFilter,
    pub sort: SearchSort,
}

fn validate_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(CoreError::InvalidInput(
            "saved search name must not be empty".to_string(),
        ));
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(CoreError::InvalidInput(format!(
            "saved search name is longer than {MAX_NAME_CHARS} characters"
        )));
    }
    Ok(name.to_string())
}

fn validate_query(query: &str) -> Result<String> {
    let query = query.trim();
    if query.is_empty() {
        return Err(CoreError::InvalidInput(
            "saved search query must not be empty".to_string(),
        ));
    }
    if query.chars().count() > MAX_QUERY_CHARS {
        return Err(CoreError::InvalidInput(format!(
            "saved search query is longer than {MAX_QUERY_CHARS} characters"
        )));
    }
    if search::sanitize_query(query).is_none() {
        return Err(CoreError::InvalidInput(
            "saved search query has no searchable terms".to_string(),
        ));
    }
    Ok(query.to_string())
}

fn validate_sort(sort: &str) -> Result<String> {
    SearchSort::parse(sort)
        .map(|sort| sort.as_str().to_string())
        .ok_or_else(|| {
            CoreError::InvalidInput(
                "saved search sort must be relevance, date, added or size".to_string(),
            )
        })
}

fn encode_filters(filters: &SavedSearchFilters) -> Result<(SavedSearchFilters, String)> {
    let filters = filters.clone().normalized()?;
    if let Some(origin) = &filters.origin {
        origin
            .parse::<Origin>()
            .map_err(|err| CoreError::InvalidInput(err.to_string()))?;
    }
    if let Some(kind) = &filters.media_kind {
        kind.parse::<MediaKind>()
            .map_err(|err| CoreError::InvalidInput(err.to_string()))?;
    }
    let json = serde_json::to_string(&filters)
        .map_err(|err| CoreError::InvalidInput(format!("filters are not serialisable: {err}")))?;
    Ok((filters, json))
}

pub async fn create(
    pool: &SqlitePool,
    user_id: Option<&str>,
    new: &NewSavedSearch,
) -> Result<SavedSearchRecord> {
    let name = validate_name(&new.name)?;
    let query = validate_query(&new.query)?;
    let sort = validate_sort(&new.sort)?;
    let (_, filters_json) = encode_filters(&new.filters)?;
    let id = new_id();
    let now = now_ms();

    sqlx::query(
        "INSERT INTO saved_searches
             (id, user_id, name, query, filters_json, sort, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(user_id)
    .bind(&name)
    .bind(&query)
    .bind(&filters_json)
    .bind(&sort)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;

    get(pool, &id)
        .await?
        .ok_or_else(|| CoreError::NotFound("saved search disappeared after insert".to_string()))
}

/// List saved searches owned by `user_id`, or every search when `all` is set.
pub async fn list(
    pool: &SqlitePool,
    user_id: Option<&str>,
    all: bool,
) -> Result<Vec<SavedSearchRecord>> {
    let mut query = QueryBuilder::<Sqlite>::new("SELECT ");
    query.push(SAVED_COLUMNS);
    query.push(" FROM saved_searches");
    if !all {
        query.push(" WHERE user_id IS ").push_bind(user_id);
    }
    query.push(" ORDER BY created_at DESC, id DESC");
    Ok(query
        .build_query_as::<SavedSearchRecord>()
        .fetch_all(pool)
        .await?)
}

pub async fn get(pool: &SqlitePool, id: &str) -> Result<Option<SavedSearchRecord>> {
    let sql = format!("SELECT {SAVED_COLUMNS} FROM saved_searches WHERE id = ?");
    Ok(sqlx::query_as::<_, SavedSearchRecord>(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?)
}

pub async fn update(
    pool: &SqlitePool,
    id: &str,
    patch: &SavedSearchPatch,
) -> Result<SavedSearchRecord> {
    let current = get(pool, id)
        .await?
        .ok_or_else(|| CoreError::NotFound(format!("saved search {id}")))?;

    let name = match &patch.name {
        Some(name) => validate_name(name)?,
        None => current.name.clone(),
    };
    let query_text = match &patch.query {
        Some(query) => validate_query(query)?,
        None => current.query.clone(),
    };
    let sort = match &patch.sort {
        Some(sort) => validate_sort(sort)?,
        None => current.sort.clone(),
    };
    let filters = match &patch.filters {
        Some(filters) => filters.clone(),
        None => serde_json::from_str(&current.filters_json).map_err(|err| {
            CoreError::InvalidInput(format!("saved search filters are invalid: {err}"))
        })?,
    };
    let (_, filters_json) = encode_filters(&filters)?;

    sqlx::query(
        "UPDATE saved_searches
            SET name = ?, query = ?, filters_json = ?, sort = ?, updated_at = ?
          WHERE id = ?",
    )
    .bind(&name)
    .bind(&query_text)
    .bind(&filters_json)
    .bind(&sort)
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;

    get(pool, id)
        .await?
        .ok_or_else(|| CoreError::NotFound(format!("saved search {id}")))
}

pub async fn delete(pool: &SqlitePool, id: &str) -> Result<bool> {
    let result = sqlx::query("DELETE FROM saved_searches WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Record that the saved search was just run.
pub async fn touch_run(pool: &SqlitePool, id: &str) -> Result<()> {
    sqlx::query("UPDATE saved_searches SET last_run_at = ? WHERE id = ?")
        .bind(now_ms())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

fn sha256_hex(value: &str) -> String {
    use std::fmt::Write as _;
    let digest = Sha256::digest(value.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Mint a new feed token. Returns the raw token exactly once; only the digest
/// is stored. Minting again rotates the token, invalidating the previous one.
pub async fn mint_feed_token(pool: &SqlitePool, id: &str) -> Result<String> {
    let exists = get(pool, id).await?;
    if exists.is_none() {
        return Err(CoreError::NotFound(format!("saved search {id}")));
    }
    let secret = hex_lower(&rand::random::<[u8; 32]>());
    let raw = format!("{id}_{secret}");
    sqlx::query("UPDATE saved_searches SET feed_token_hash = ?, updated_at = ? WHERE id = ?")
        .bind(sha256_hex(&secret))
        .bind(now_ms())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(raw)
}

/// Revoke the feed token. Returns false when the search did not exist or had no
/// token.
pub async fn revoke_feed_token(pool: &SqlitePool, id: &str) -> Result<bool> {
    let result = sqlx::query(
        "UPDATE saved_searches
            SET feed_token_hash = NULL, updated_at = ?
          WHERE id = ? AND feed_token_hash IS NOT NULL",
    )
    .bind(now_ms())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Resolve a raw feed token. The id is looked up by primary key and the secret
/// digest is compared in constant time.
pub async fn resolve_feed_token(
    pool: &SqlitePool,
    token: &str,
) -> Result<Option<SavedSearchRecord>> {
    let Some((id, secret)) = split_feed_token(token) else {
        return Ok(None);
    };
    let Some(record) = get(pool, id).await? else {
        return Ok(None);
    };
    let Some(stored) = record.feed_token_hash.as_deref() else {
        return Ok(None);
    };
    if constant_time_eq(stored, &sha256_hex(secret)) {
        Ok(Some(record))
    } else {
        Ok(None)
    }
}

fn split_feed_token(token: &str) -> Option<(&str, &str)> {
    let (id, secret) = token.split_once('_')?;
    if id.len() != 26 || !id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return None;
    }
    if secret.len() != 64 || !secret.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some((id, secret))
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Compare two same-length strings without an early exit.
pub fn constant_time_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

/// Decode the stored filters and map them onto the live search types.
pub async fn resolve(pool: &SqlitePool, record: &SavedSearchRecord) -> Result<ResolvedSavedSearch> {
    let filters: SavedSearchFilters =
        serde_json::from_str(&record.filters_json).map_err(|err| {
            CoreError::InvalidInput(format!("saved search filters are invalid: {err}"))
        })?;
    let sort = SearchSort::parse(&record.sort).ok_or_else(|| {
        CoreError::InvalidInput(format!("saved search sort {:?} is invalid", record.sort))
    })?;

    let collection_id = match filters.collection.as_deref() {
        Some(value) => {
            if let Some(found) = collections::get_by_slug(pool, value).await? {
                Some(found.id)
            } else if let Some(found) = collections::get(pool, value).await? {
                Some(found.id)
            } else {
                return Err(CoreError::NotFound(format!("collection {value:?}")));
            }
        }
        None => None,
    };

    let tag = filters.tag.as_deref().map(|value| {
        let (namespace, tag_value) = crate::repos::tags::split_tag(value);
        (namespace.to_string(), tag_value.to_string())
    });

    Ok(ResolvedSavedSearch {
        query: record.query.clone(),
        filters: filters.clone(),
        filter: SearchFilter {
            origin: filters.origin.clone(),
            media_kind: filters.media_kind.clone(),
            collection_id,
            tag,
            ..Default::default()
        },
        sort,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_roundtrip_and_compare_in_constant_time() {
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "ab"));
        assert!(split_feed_token("01ARZ3NDEKTSV4RRFFQ69G5FAV_deadbeef").is_none());
        let id = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let secret = "a".repeat(64);
        assert!(split_feed_token(&format!("{id}_{secret}")).is_some());
        assert!(split_feed_token(&format!("{id}_zz")).is_none());
    }
}
