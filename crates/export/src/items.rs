//! Item loading, filtering and payload naming for exports.

use std::collections::HashMap;

use localwayback_core::ids::now_ms;
use sqlx::{QueryBuilder, Sqlite, SqlitePool};

use crate::error::Result;
use crate::scope::{ExportEstimate, ExportFormat, ExportScope};

/// One item row plus the blob digests needed for manifests and JSONL.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ExportItem {
    pub id: String,
    pub title: String,
    pub original_filename: Option<String>,
    pub primary_blob_hash: Option<String>,
    pub mime: Option<String>,
    pub origin: String,
    pub origin_verified: String,
    pub source_ref: Option<String>,
    pub provenance_json: Option<String>,
    pub size_bytes: Option<i64>,
    pub created_at: i64,
    pub sha256: Option<String>,
    pub blob_size: Option<i64>,
}

impl ExportItem {
    /// Byte size preferring the item row, falling back to the blob row.
    pub fn effective_size(&self) -> i64 {
        self.size_bytes.or(self.blob_size).unwrap_or(0).max(0)
    }

    /// Parsed provenance, or the raw string when it is not valid JSON.
    pub fn provenance_value(&self) -> Option<serde_json::Value> {
        let raw = self.provenance_json.as_deref()?.trim();
        if raw.is_empty() {
            return None;
        }
        Some(
            serde_json::from_str(raw)
                .unwrap_or_else(|_| serde_json::Value::String(raw.to_string())),
        )
    }
}

fn scope_clause<'a>(
    query: &mut QueryBuilder<'a, Sqlite>,
    scope: &'a ExportScope,
    require_blob: bool,
) {
    query
        .push(" FROM items i LEFT JOIN blobs b ON b.blake3_hex = i.primary_blob_hash")
        .push(" WHERE i.deleted_at IS NULL")
        .push(" AND i.visibility <> 'private'")
        .push(" AND (i.embargo_until IS NULL OR i.embargo_until <= ")
        .push_bind(now_ms())
        .push(")");
    if require_blob {
        query.push(" AND i.primary_blob_hash IS NOT NULL");
    }
    match scope {
        ExportScope::Item { id } => {
            query.push(" AND i.id = ").push_bind(id);
        }
        ExportScope::Collection { id } => {
            query
                .push(
                    " AND EXISTS (SELECT 1 FROM item_collections ic
                       WHERE ic.item_id = i.id AND ic.collection_id = ",
                )
                .push_bind(id)
                .push(")");
        }
        ExportScope::Archive => {}
    }
}

/// Load every item in a scope in deterministic order.
///
/// Bag payload loading skips blob-less items; JSONL keeps them.
pub async fn load_items(
    pool: &SqlitePool,
    scope: &ExportScope,
    format: ExportFormat,
) -> Result<Vec<ExportItem>> {
    let mut query = QueryBuilder::<Sqlite>::new(
        "SELECT i.id, i.title, i.original_filename, i.primary_blob_hash, i.mime,
                i.origin, i.origin_verified, i.source_ref, i.provenance_json,
                i.size_bytes, i.created_at,
                b.sha256_hex AS sha256, b.size_bytes AS blob_size",
    );
    scope_clause(&mut query, scope, format == ExportFormat::Bagit);
    query.push(" ORDER BY i.created_at ASC, i.id ASC");
    let rows = query.build_query_as::<ExportItem>().fetch_all(pool).await?;
    Ok(rows)
}

/// Count and byte estimate for the scope picker.
pub async fn estimate(
    pool: &SqlitePool,
    scope: &ExportScope,
    format: ExportFormat,
) -> Result<ExportEstimate> {
    #[derive(sqlx::FromRow)]
    struct Row {
        items: i64,
        bytes: i64,
    }
    let mut query = QueryBuilder::<Sqlite>::new(
        "SELECT COUNT(*) AS items,
                COALESCE(SUM(COALESCE(i.size_bytes, b.size_bytes, 0)), 0) AS bytes",
    );
    scope_clause(&mut query, scope, format == ExportFormat::Bagit);
    let row = query.build_query_as::<Row>().fetch_one(pool).await?;
    Ok(ExportEstimate {
        items: row.items,
        bytes: row.bytes,
    })
}

/// `item_id -> ["year:1998", "zine"]`, sorted per item.
pub async fn load_tags(pool: &SqlitePool, ids: &[String]) -> Result<HashMap<String, Vec<String>>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for chunk in ids.chunks(400) {
        let mut query = QueryBuilder::<Sqlite>::new(
            "SELECT it.item_id, t.namespace, t.value
             FROM item_tags it JOIN tags t ON t.id = it.tag_id
             WHERE it.item_id IN (",
        );
        {
            let mut separated = query.separated(", ");
            for id in chunk {
                separated.push_bind(id);
            }
        }
        query.push(")");
        let rows = query
            .build_query_as::<(String, String, String)>()
            .fetch_all(pool)
            .await?;
        for (item_id, namespace, value) in rows {
            let tag = if namespace.is_empty() {
                value
            } else {
                format!("{namespace}:{value}")
            };
            out.entry(item_id).or_default().push(tag);
        }
    }
    for tags in out.values_mut() {
        tags.sort();
    }
    Ok(out)
}

/// `item_id -> [collection slugs]`, sorted per item.
pub async fn load_collections(
    pool: &SqlitePool,
    ids: &[String],
) -> Result<HashMap<String, Vec<String>>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for chunk in ids.chunks(400) {
        let mut query = QueryBuilder::<Sqlite>::new(
            "SELECT ic.item_id, c.slug
             FROM item_collections ic JOIN collections c ON c.id = ic.collection_id
             WHERE ic.item_id IN (",
        );
        {
            let mut separated = query.separated(", ");
            for id in chunk {
                separated.push_bind(id);
            }
        }
        query.push(")");
        let rows = query
            .build_query_as::<(String, String)>()
            .fetch_all(pool)
            .await?;
        for (item_id, slug) in rows {
            out.entry(item_id).or_default().push(slug);
        }
    }
    for slugs in out.values_mut() {
        slugs.sort();
    }
    Ok(out)
}

/// Safe payload component: no separators, no traversal, bounded, never empty.
///
/// Unicode letters are preserved; path separators and control characters are
/// replaced. The result can be joined under `data/` without escaping it.
pub fn safe_filename(raw: Option<&str>, fallback: &str) -> String {
    let Some(raw) = raw else {
        return fallback_component(fallback);
    };
    let basename = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let cleaned: String = basename
        .chars()
        .map(|ch| {
            if ch.is_control() || ch == '\0' || ch == '/' || ch == '\\' {
                '_'
            } else {
                ch
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_start_matches('.').trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return fallback_component(fallback);
    }
    trimmed.chars().take(200).collect()
}

fn fallback_component(fallback: &str) -> String {
    let cleaned: String = fallback
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "payload.bin".to_string()
    } else {
        cleaned
    }
}

/// Item id as a single safe path component.
pub fn safe_component(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "item".to_string()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traversal_and_unicode_are_flattened() {
        assert_eq!(safe_filename(Some("../../etc/passwd"), "x"), "passwd");
        assert_eq!(safe_filename(Some("..\\..\\boot.ini"), "x"), "boot.ini");
        assert_eq!(safe_filename(Some("a\0b\nc.txt"), "x"), "a_b_c.txt");
        assert_eq!(safe_filename(Some("..."), "x"), "x");
        assert_eq!(safe_filename(Some(""), "x"), "x");
        let unicode = safe_filename(Some("café 1977.txt"), "x");
        assert_eq!(unicode, "café 1977.txt");
        assert!(!unicode.contains('/'));
    }

    #[test]
    fn long_and_empty_fallbacks_are_bounded() {
        let long = safe_filename(Some(&"x".repeat(10_000)), "x");
        assert_eq!(long.chars().count(), 200);
        assert_eq!(safe_filename(None, "file-abc"), "file-abc");
        assert_eq!(safe_component("../x/y"), "___x_y");
    }
}
