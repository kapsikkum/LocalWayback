//! SQLite FTS5 search and facet counts.
//!
//! `items_fts` is a standalone FTS5 table kept in sync by triggers for the
//! item fields, and by `refresh_item` after tag/collection links change. It is
//! rebuildable from canonical tables at any time (`reindex`).

use crate::db::QueryBuilder;
use serde::{Deserialize, Serialize};
use sqlx::AnyPool;

use crate::access::Access;
use crate::error::{CoreError, Result};
use crate::repos::items::{ITEM_COLUMNS_I, ItemRecord};

/// Page of search results. Search uses offset pagination because ranking is not
/// a stable cursor; the plain item listing uses cursors.
#[derive(Debug, Clone, Serialize)]
pub struct SearchPage {
    pub items: Vec<ItemRecord>,
    pub total: i64,
}

#[derive(Debug, Clone, Default, Serialize, sqlx::FromRow)]
pub struct FacetCount {
    pub key: String,
    pub label: Option<String>,
    pub count: i64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Facets {
    pub origins: Vec<FacetCount>,
    pub media_kinds: Vec<FacetCount>,
    pub tags: Vec<FacetCount>,
    pub collections: Vec<FacetCount>,
}

#[derive(Debug, Clone, Default)]
pub struct SearchFilter {
    pub origin: Option<String>,
    pub media_kind: Option<String>,
    pub collection_id: Option<String>,
    pub tag: Option<(String, String)>,
}

/// Result ordering for search and feeds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchSort {
    #[default]
    Relevance,
    Date,
    Added,
    Size,
}

impl SearchSort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Relevance => "relevance",
            Self::Date => "date",
            Self::Added => "added",
            Self::Size => "size",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "relevance" | "relevance_desc" | "" => Some(Self::Relevance),
            "date" | "date_desc" => Some(Self::Date),
            "added" | "added_desc" => Some(Self::Added),
            "size" | "size_desc" => Some(Self::Size),
            _ => None,
        }
    }

    fn order_by(self) -> &'static str {
        match self {
            Self::Relevance => " ORDER BY bm25(items_fts), i.id DESC",
            Self::Date => " ORDER BY i.created_at DESC, i.id DESC",
            Self::Added => " ORDER BY i.updated_at DESC, i.id DESC",
            Self::Size => " ORDER BY COALESCE(i.size_bytes, 0) DESC, i.id DESC",
        }
    }

    fn order_by_postgres(self) -> &'static str {
        match self {
            Self::Relevance => {
                " ORDER BY ts_rank_cd(i.search_vector, to_tsquery('simple', $1)) DESC, i.id DESC"
            }
            Self::Date => " ORDER BY i.created_at DESC, i.id DESC",
            Self::Added => " ORDER BY i.updated_at DESC, i.id DESC",
            Self::Size => " ORDER BY COALESCE(i.size_bytes, 0) DESC, i.id DESC",
        }
    }
}

/// Turn user input into a safe FTS5 query.
///
/// Only alphanumeric tokens (plus `_` and `-`) survive, each becomes a quoted
/// prefix term, and at most 16 terms are used. This prevents FTS syntax errors
/// and operator injection from hostile query strings.
pub fn sanitize_query(input: &str) -> Option<String> {
    let mut terms = Vec::new();
    for raw in input.split_whitespace().take(16) {
        let cleaned: String = raw
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
            .take(64)
            .collect();
        if !cleaned.is_empty() {
            terms.push(format!("\"{cleaned}\"*"));
        }
    }
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" AND "))
    }
}

/// PostgreSQL `to_tsquery` form. Terms are quoted and prefix-matched; the
/// same character filter as the SQLite sanitizer keeps operators out.
pub fn sanitize_query_postgres(input: &str) -> Option<String> {
    let mut terms = Vec::new();
    for raw in input.split_whitespace().take(16) {
        let cleaned: String = raw
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
            .take(64)
            .collect();
        if !cleaned.is_empty() {
            terms.push(format!("'{cleaned}':*"));
        }
    }
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" & "))
    }
}

fn apply_filters(query: &mut QueryBuilder<'_>, filter: &SearchFilter) {
    if let Some(origin) = &filter.origin {
        query.push(" AND i.origin = ").push_bind(origin.clone());
    }
    if let Some(kind) = &filter.media_kind {
        query.push(" AND i.media_kind = ").push_bind(kind.clone());
    }
    if let Some(collection_id) = &filter.collection_id {
        query
            .push(
                " AND EXISTS (SELECT 1 FROM item_collections ic
                   WHERE ic.item_id = i.id AND ic.collection_id = ",
            )
            .push_bind(collection_id.clone())
            .push(")");
    }
    if let Some((namespace, value)) = &filter.tag {
        query
            .push(
                " AND EXISTS (SELECT 1 FROM item_tags it JOIN tags t ON t.id = it.tag_id
                   WHERE it.item_id = i.id AND t.namespace = ",
            )
            .push_bind(namespace.clone())
            .push(" AND t.value = ")
            .push_bind(value.clone())
            .push(")");
    }
}

pub async fn search(
    pool: &AnyPool,
    raw_query: &str,
    filter: &SearchFilter,
    limit: i64,
    offset: i64,
    access: Access,
) -> Result<SearchPage> {
    search_with_sort(
        pool,
        raw_query,
        filter,
        SearchSort::Relevance,
        limit,
        offset,
        access,
    )
    .await
}

/// Search with an explicit result ordering.
pub async fn search_with_sort(
    pool: &AnyPool,
    raw_query: &str,
    filter: &SearchFilter,
    sort: SearchSort,
    limit: i64,
    offset: i64,
    access: Access,
) -> Result<SearchPage> {
    if crate::db::is_postgres() {
        return search_postgres(pool, raw_query, filter, sort, limit, offset, access).await;
    }
    let Some(query_text) = sanitize_query(raw_query) else {
        return Err(CoreError::InvalidInput(
            "search query has no searchable terms".to_string(),
        ));
    };
    let limit = limit.clamp(1, 200);
    let offset = offset.clamp(0, 100_000);

    let mut query = QueryBuilder::new("SELECT ");
    query.push(ITEM_COLUMNS_I);
    query.push(
        " FROM items_fts JOIN items i ON i.id = items_fts.item_id
          WHERE items_fts MATCH ",
    );
    query.push_bind(&query_text);
    query.push(" AND ").push(access.item_clause("i", true));
    apply_filters(&mut query, filter);
    query.push(sort.order_by());
    query
        .push(" LIMIT ")
        .push_bind(limit)
        .push(" OFFSET ")
        .push_bind(offset);
    let items = query.build_query_as::<ItemRecord>().fetch_all(pool).await?;

    let mut count_query = QueryBuilder::new(
        "SELECT COUNT(*) FROM items_fts JOIN items i ON i.id = items_fts.item_id
         WHERE items_fts MATCH ",
    );
    count_query.push_bind(&query_text);
    count_query
        .push(" AND ")
        .push(access.item_clause("i", true));
    apply_filters(&mut count_query, filter);
    let total: i64 = count_query.build_query_scalar().fetch_one(pool).await?;

    Ok(SearchPage { items, total })
}

/// Search restricted to items a token-gated feed may expose. Feeds never have
/// a signed-in principal, so this is always the public visibility rule.
pub async fn visible_for_feed(
    pool: &AnyPool,
    raw_query: &str,
    filter: &SearchFilter,
    sort: SearchSort,
    limit: i64,
) -> Result<SearchPage> {
    search_with_sort(pool, raw_query, filter, sort, limit, 0, Access::PUBLIC).await
}

pub async fn facets(pool: &AnyPool, raw_query: &str, access: Access) -> Result<Facets> {
    if crate::db::is_postgres() {
        return facets_postgres(pool, raw_query, access).await;
    }
    let Some(query_text) = sanitize_query(raw_query) else {
        return Err(CoreError::InvalidInput(
            "search query has no searchable terms".to_string(),
        ));
    };

    let visible = access.item_clause("i", true);

    let origins = crate::db::query_as::<FacetCount>(&format!(
        "WITH matched AS (SELECT item_id FROM items_fts WHERE items_fts MATCH ?)
         SELECT i.origin AS key, NULL AS label, COUNT(*) AS count
         FROM items i JOIN matched m ON m.item_id = i.id
         WHERE {visible}
         GROUP BY i.origin ORDER BY count DESC, key ASC"
    ))
    .bind(&query_text)
    .fetch_all(pool)
    .await?;

    let media_kinds = crate::db::query_as::<FacetCount>(&format!(
        "WITH matched AS (SELECT item_id FROM items_fts WHERE items_fts MATCH ?)
         SELECT COALESCE(i.media_kind, 'other') AS key, NULL AS label, COUNT(*) AS count
         FROM items i JOIN matched m ON m.item_id = i.id
         WHERE {visible}
         GROUP BY COALESCE(i.media_kind, 'other') ORDER BY count DESC, key ASC"
    ))
    .bind(&query_text)
    .fetch_all(pool)
    .await?;

    let tags = crate::db::query_as::<FacetCount>(&format!(
        "WITH matched AS (SELECT item_id FROM items_fts WHERE items_fts MATCH ?)
         SELECT t.namespace || CASE WHEN t.namespace = '' THEN t.value ELSE ':' || t.value END AS key,
                t.value AS label,
                COUNT(*) AS count
         FROM tags t
         JOIN item_tags it ON it.tag_id = t.id
         JOIN matched m ON m.item_id = it.item_id
         JOIN items i ON i.id = it.item_id AND {visible}
         GROUP BY t.id, t.namespace, t.value
         ORDER BY count DESC, key ASC LIMIT 100"
    ))
    .bind(&query_text)
    .fetch_all(pool)
    .await?;

    let collections = crate::db::query_as::<FacetCount>(&format!(
        "WITH matched AS (SELECT item_id FROM items_fts WHERE items_fts MATCH ?)
         SELECT c.slug AS key, c.name AS label, COUNT(*) AS count
         FROM collections c
         JOIN item_collections ic ON ic.collection_id = c.id
         JOIN matched m ON m.item_id = ic.item_id
         JOIN items i ON i.id = ic.item_id AND {visible}
         GROUP BY c.id, c.slug, c.name
         ORDER BY count DESC, key ASC LIMIT 100"
    ))
    .bind(&query_text)
    .fetch_all(pool)
    .await?;

    Ok(Facets {
        origins,
        media_kinds,
        tags,
        collections,
    })
}

/// Recompute the tag/collection columns for one item.
///
/// Updating `items` fires the FTS update trigger, which re-reads both link
/// tables. Call this after attaching or detaching tags/collections.
pub async fn refresh_item(pool: &AnyPool, item_id: &str) -> Result<()> {
    crate::db::query("UPDATE items SET updated_at = updated_at WHERE id = ?")
        .bind(item_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Rebuild `items_fts` from canonical tables. Returns indexed item count.
pub async fn reindex(pool: &AnyPool) -> Result<u64> {
    if crate::db::is_postgres() {
        let result = crate::db::query("UPDATE items SET updated_at = updated_at")
            .execute(pool)
            .await?;
        return Ok(result.rows_affected());
    }
    let mut tx = crate::db::begin_write(pool).await?;
    crate::db::query("DELETE FROM items_fts")
        .execute(&mut *tx)
        .await?;
    let result = crate::db::query(
        "INSERT INTO items_fts (rowid, item_id, title, description, filename, tags, collections)
         SELECT
             i.rowid,
             i.id,
             i.title,
             i.description,
             i.original_filename,
             COALESCE((
                 SELECT group_concat(
                     t.namespace || CASE WHEN t.namespace = '' THEN t.value ELSE ':' || t.value END,
                     ' '
                 )
                 FROM item_tags it JOIN tags t ON t.id = it.tag_id
                 WHERE it.item_id = i.id
             ), ''),
             COALESCE((
                 SELECT group_concat(c.name, ' ')
                 FROM item_collections ic JOIN collections c ON c.id = ic.collection_id
                 WHERE ic.item_id = i.id
             ), '')
         FROM items i
         WHERE i.deleted_at IS NULL",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(result.rows_affected())
}

async fn search_postgres(
    pool: &AnyPool,
    raw_query: &str,
    filter: &SearchFilter,
    sort: SearchSort,
    limit: i64,
    offset: i64,
    access: Access,
) -> Result<SearchPage> {
    let Some(query_text) = sanitize_query_postgres(raw_query) else {
        return Err(CoreError::InvalidInput(
            "search query has no searchable terms".to_string(),
        ));
    };
    let limit = limit.clamp(1, 200);
    let offset = offset.clamp(0, 100_000);

    let mut query = QueryBuilder::new("SELECT ");
    query.push(ITEM_COLUMNS_I);
    query.push(
        " FROM items i
          WHERE i.search_vector @@ to_tsquery('simple', ",
    );
    query.push_bind(query_text.clone());
    query.push(")");
    query.push(" AND ").push(access.item_clause("i", true));
    apply_filters(&mut query, filter);
    query.push(sort.order_by_postgres());
    query
        .push(" LIMIT ")
        .push_bind(limit)
        .push(" OFFSET ")
        .push_bind(offset);
    let items = query.build_query_as::<ItemRecord>().fetch_all(pool).await?;

    let mut count_query = QueryBuilder::new(
        "SELECT COUNT(*) FROM items i
         WHERE i.search_vector @@ to_tsquery('simple', ",
    );
    count_query.push_bind(query_text);
    count_query.push(")");
    count_query
        .push(" AND ")
        .push(access.item_clause("i", true));
    apply_filters(&mut count_query, filter);
    let total: i64 = count_query.build_query_scalar().fetch_one(pool).await?;

    Ok(SearchPage { items, total })
}

async fn facets_postgres(pool: &AnyPool, raw_query: &str, access: Access) -> Result<Facets> {
    let Some(query_text) = sanitize_query_postgres(raw_query) else {
        return Err(CoreError::InvalidInput(
            "search query has no searchable terms".to_string(),
        ));
    };
    let visible = access.item_clause("i", true);

    let origins = crate::db::query_as::<FacetCount>(&format!(
        "WITH matched AS (
             SELECT id FROM items
             WHERE search_vector @@ to_tsquery('simple', ?) AND deleted_at IS NULL
         )
         SELECT i.origin AS key, NULL::text AS label, COUNT(*) AS count
         FROM items i JOIN matched m ON m.id = i.id
         WHERE {visible}
         GROUP BY i.origin ORDER BY count DESC, key ASC"
    ))
    .bind(&query_text)
    .fetch_all(pool)
    .await?;

    let media_kinds = crate::db::query_as::<FacetCount>(&format!(
        "WITH matched AS (
             SELECT id FROM items
             WHERE search_vector @@ to_tsquery('simple', ?) AND deleted_at IS NULL
         )
         SELECT COALESCE(i.media_kind, 'other') AS key, NULL::text AS label, COUNT(*) AS count
         FROM items i JOIN matched m ON m.id = i.id
         WHERE {visible}
         GROUP BY COALESCE(i.media_kind, 'other') ORDER BY count DESC, key ASC"
    ))
    .bind(&query_text)
    .fetch_all(pool)
    .await?;

    let tags = crate::db::query_as::<FacetCount>(&format!(
        "WITH matched AS (
             SELECT id FROM items
             WHERE search_vector @@ to_tsquery('simple', ?) AND deleted_at IS NULL
         )
         SELECT t.namespace || CASE WHEN t.namespace = '' THEN t.value ELSE ':' || t.value END AS key,
                t.value AS label,
                COUNT(*) AS count
         FROM tags t
         JOIN item_tags it ON it.tag_id = t.id
         JOIN matched m ON m.id = it.item_id
         JOIN items i ON i.id = it.item_id AND {visible}
         GROUP BY t.id, t.namespace, t.value
         ORDER BY count DESC, key ASC LIMIT 100"
    ))
    .bind(&query_text)
    .fetch_all(pool)
    .await?;

    let collections = crate::db::query_as::<FacetCount>(&format!(
        "WITH matched AS (
             SELECT id FROM items
             WHERE search_vector @@ to_tsquery('simple', ?) AND deleted_at IS NULL
         )
         SELECT c.slug AS key, c.name AS label, COUNT(*) AS count
         FROM collections c
         JOIN item_collections ic ON ic.collection_id = c.id
         JOIN matched m ON m.id = ic.item_id
         JOIN items i ON i.id = ic.item_id AND {visible}
         GROUP BY c.id, c.slug, c.name
         ORDER BY count DESC, key ASC LIMIT 100"
    ))
    .bind(&query_text)
    .fetch_all(pool)
    .await?;

    Ok(Facets {
        origins,
        media_kinds,
        tags,
        collections,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostile_queries_are_neutralised() {
        assert_eq!(
            sanitize_query("hello world").as_deref(),
            Some("\"hello\"* AND \"world\"*")
        );
        assert_eq!(
            sanitize_query("NEAR(a b) OR \"x\" -y").as_deref(),
            Some("\"NEARa\"* AND \"b\"* AND \"OR\"* AND \"x\"* AND \"-y\"*")
        );
        assert_eq!(sanitize_query("   ...   "), None);
        assert_eq!(sanitize_query(""), None);
        let long = "a".repeat(500);
        let query = sanitize_query(&long).expect("query");
        assert!(query.len() <= 70, "{query}");
    }
}
