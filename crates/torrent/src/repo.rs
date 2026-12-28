//! Typed queries for the torrent metadata tables.

use localwayback_core::db::{DbBool, QueryBuilder};
use sqlx::AnyPool;

use crate::error::Result;
use crate::model::{
    ParsedFile, ParsedTracker, TorrentCounts, TorrentDetail, TorrentFacets, TorrentFileRecord,
    TorrentFilter, TorrentRecord, TorrentSourceRecord, TorrentTrackerRecord, TorrentWebseedRecord,
};

const TORRENT_COLUMNS: &str = "info_hash, info_hash_v2, name, total_bytes, piece_length,
     file_count, torrent_blob_hash, magnet, comment, created_by, creation_date, private,
     is_hybrid, state, download_policy, source, source_ref, kind, first_seen_at, last_seen_at,
     indexed_at, availability_pct, bytes_held, created_at, updated_at";

pub struct NewTorrent<'a> {
    pub info_hash: &'a str,
    pub info_hash_v2: Option<&'a str>,
    pub name: &'a str,
    pub total_bytes: u64,
    pub piece_length: Option<i64>,
    pub torrent_blob_hash: Option<&'a str>,
    pub magnet: Option<&'a str>,
    pub comment: Option<&'a str>,
    pub created_by: Option<&'a str>,
    pub creation_date: Option<i64>,
    pub private: bool,
    pub is_hybrid: bool,
    pub state: &'a str,
    pub download_policy: &'a str,
    pub source: &'a str,
    pub source_ref: Option<&'a str>,
    pub kind: &'a str,
    pub indexed: bool,
}

pub async fn insert(pool: &AnyPool, new: &NewTorrent<'_>, now: i64) -> Result<()> {
    let total_bytes = i64::try_from(new.total_bytes).unwrap_or(i64::MAX);
    localwayback_core::db::query(
        "INSERT INTO torrents
             (info_hash, info_hash_v2, name, total_bytes, piece_length, file_count,
              torrent_blob_hash, magnet, comment, created_by, creation_date, private,
              is_hybrid, state, download_policy, source, source_ref, kind, first_seen_at,
              last_seen_at, indexed_at, availability_pct, bytes_held, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, 0, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, 0, ?, ?)",
    )
    .bind(new.info_hash)
    .bind(new.info_hash_v2)
    .bind(new.name)
    .bind(total_bytes)
    .bind(new.piece_length)
    .bind(new.torrent_blob_hash)
    .bind(new.magnet)
    .bind(new.comment)
    .bind(new.created_by)
    .bind(new.creation_date)
    .bind(DbBool(new.private))
    .bind(DbBool(new.is_hybrid))
    .bind(new.state)
    .bind(new.download_policy)
    .bind(new.source)
    .bind(new.source_ref)
    .bind(new.kind)
    .bind(now)
    .bind(now)
    .bind(if new.indexed { Some(now) } else { None })
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn get(pool: &AnyPool, info_hash: &str) -> Result<Option<TorrentRecord>> {
    let sql = format!(
        "SELECT {TORRENT_COLUMNS} FROM torrents
         WHERE info_hash = ? OR info_hash_v2 = ? LIMIT 1"
    );
    let row = localwayback_core::db::query_as::<TorrentRecord>(&sql)
        .bind(info_hash)
        .bind(info_hash)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

pub async fn touch(pool: &AnyPool, info_hash: &str, now: i64) -> Result<()> {
    localwayback_core::db::query(
        "UPDATE torrents SET last_seen_at = ?, updated_at = ? WHERE info_hash = ?",
    )
    .bind(now)
    .bind(now)
    .bind(info_hash)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_magnet_if_null(
    pool: &AnyPool,
    info_hash: &str,
    magnet: &str,
    now: i64,
) -> Result<()> {
    localwayback_core::db::query(
        "UPDATE torrents SET magnet = COALESCE(magnet, ?), updated_at = ? WHERE info_hash = ?",
    )
    .bind(magnet)
    .bind(now)
    .bind(info_hash)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn insert_files(
    pool: &AnyPool,
    info_hash: &str,
    files: &[ParsedFile],
    now: i64,
) -> Result<()> {
    let mut tx = localwayback_core::db::begin_write(pool).await?;
    for file in files {
        localwayback_core::db::query(
            "INSERT INTO torrent_files
                 (info_hash, idx, path, size_bytes, blob_hash, state, created_at, updated_at)
             VALUES (?, ?, ?, ?, NULL, 'missing', ?, ?)",
        )
        .bind(info_hash)
        .bind(file.idx)
        .bind(&file.path)
        .bind(i64::try_from(file.size_bytes).unwrap_or(i64::MAX))
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    localwayback_core::db::query(
        "UPDATE torrents SET file_count = ?, updated_at = ? WHERE info_hash = ?",
    )
    .bind(i64::try_from(files.len()).unwrap_or(i64::MAX))
    .bind(now)
    .bind(info_hash)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn insert_trackers(
    pool: &AnyPool,
    info_hash: &str,
    trackers: &[ParsedTracker],
    now: i64,
) -> Result<()> {
    for tracker in trackers {
        localwayback_core::db::query(
            "INSERT INTO torrent_trackers (info_hash, url, tier, kind, created_at)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT DO NOTHING",
        )
        .bind(info_hash)
        .bind(&tracker.url)
        .bind(tracker.tier)
        .bind(&tracker.kind)
        .bind(now)
        .execute(pool)
        .await?;
    }
    Ok(())
}

pub async fn insert_webseeds(
    pool: &AnyPool,
    info_hash: &str,
    webseeds: &[String],
    now: i64,
) -> Result<()> {
    for url in webseeds {
        localwayback_core::db::query(
            "INSERT INTO torrent_webseeds (info_hash, url, created_at)
             VALUES (?, ?, ?)
             ON CONFLICT DO NOTHING",
        )
        .bind(info_hash)
        .bind(url)
        .bind(now)
        .execute(pool)
        .await?;
    }
    Ok(())
}

pub async fn ensure_source(
    pool: &AnyPool,
    kind: &str,
    value: &str,
    include_json: &str,
    now: i64,
) -> Result<String> {
    let id = localwayback_core::ids::new_id();
    localwayback_core::db::query(
        "INSERT INTO torrent_sources
             (id, kind, value, policy, include_json, enabled, created_at, last_run_at)
         VALUES (?, ?, ?, 'metadata', ?, 1, ?, ?)
         ON CONFLICT (kind, value) DO UPDATE SET
             include_json = excluded.include_json,
             last_run_at = excluded.last_run_at",
    )
    .bind(&id)
    .bind(kind)
    .bind(value)
    .bind(include_json)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;
    let source_id: String = localwayback_core::db::query_scalar(
        "SELECT id FROM torrent_sources WHERE kind = ? AND value = ?",
    )
    .bind(kind)
    .bind(value)
    .fetch_one(pool)
    .await?;
    Ok(source_id)
}

pub async fn link_source(pool: &AnyPool, info_hash: &str, source_id: &str, now: i64) -> Result<()> {
    localwayback_core::db::query(
        "INSERT INTO torrent_source_links (info_hash, source_id, seen_at)
         VALUES (?, ?, ?)
         ON CONFLICT (info_hash, source_id) DO UPDATE SET seen_at = excluded.seen_at",
    )
    .bind(info_hash)
    .bind(source_id)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn add_source(
    pool: &AnyPool,
    info_hash: &str,
    source_kind: &str,
    value: &str,
    now: i64,
) -> Result<()> {
    let include = serde_json::json!({ "info_hash": info_hash }).to_string();
    let source_id = ensure_source(pool, source_kind, value, &include, now).await?;
    link_source(pool, info_hash, &source_id, now).await
}

pub async fn files(pool: &AnyPool, info_hash: &str) -> Result<Vec<TorrentFileRecord>> {
    let rows = localwayback_core::db::query_as::<TorrentFileRecord>(
        "SELECT info_hash, idx, path, size_bytes, blob_hash, state
         FROM torrent_files WHERE info_hash = ? ORDER BY idx",
    )
    .bind(info_hash)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn trackers(pool: &AnyPool, info_hash: &str) -> Result<Vec<TorrentTrackerRecord>> {
    let rows = localwayback_core::db::query_as::<TorrentTrackerRecord>(
        "SELECT info_hash, url, tier, kind FROM torrent_trackers
         WHERE info_hash = ? ORDER BY tier, url",
    )
    .bind(info_hash)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn webseeds(pool: &AnyPool, info_hash: &str) -> Result<Vec<TorrentWebseedRecord>> {
    let rows = localwayback_core::db::query_as::<TorrentWebseedRecord>(
        "SELECT info_hash, url FROM torrent_webseeds WHERE info_hash = ? ORDER BY url",
    )
    .bind(info_hash)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn sources(pool: &AnyPool, info_hash: &str) -> Result<Vec<TorrentSourceRecord>> {
    let rows = localwayback_core::db::query_as::<TorrentSourceRecord>(
        "SELECT s.id, s.kind, s.value, s.policy, s.include_json, s.enabled,
                s.created_at, s.last_run_at
         FROM torrent_sources s
         JOIN torrent_source_links l ON l.source_id = s.id
         WHERE l.info_hash = ?
         ORDER BY s.created_at, s.kind, s.value",
    )
    .bind(info_hash)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn detail(pool: &AnyPool, info_hash: &str) -> Result<Option<TorrentDetail>> {
    let Some(torrent) = get(pool, info_hash).await? else {
        return Ok(None);
    };
    let files = files(pool, &torrent.info_hash).await?;
    let trackers = trackers(pool, &torrent.info_hash).await?;
    let webseeds = webseeds(pool, &torrent.info_hash).await?;
    let sources = sources(pool, &torrent.info_hash).await?;
    Ok(Some(TorrentDetail {
        torrent,
        files,
        trackers,
        webseeds,
        sources,
    }))
}

pub async fn set_policy(pool: &AnyPool, info_hash: &str, policy: &str, now: i64) -> Result<bool> {
    let result = localwayback_core::db::query(
        "UPDATE torrents SET download_policy = ?, updated_at = ? WHERE info_hash = ?",
    )
    .bind(policy)
    .bind(now)
    .bind(info_hash)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Recompute held bytes and availability from verified file rows.
pub async fn refresh_availability(pool: &AnyPool, info_hash: &str, now: i64) -> Result<()> {
    let held: Option<i64> = localwayback_core::db::query_scalar(
        "SELECT CAST(COALESCE(SUM(size_bytes), 0) AS BIGINT) FROM torrent_files
         WHERE info_hash = ? AND state = 'present' AND blob_hash IS NOT NULL",
    )
    .bind(info_hash)
    .fetch_one(pool)
    .await?;
    let total: Option<i64> =
        localwayback_core::db::query_scalar("SELECT total_bytes FROM torrents WHERE info_hash = ?")
            .bind(info_hash)
            .fetch_one(pool)
            .await?;
    let held = held.unwrap_or(0).max(0);
    let total = total.unwrap_or(0).max(0);
    let pct = if total > 0 {
        (held as f64 / total as f64).clamp(0.0, 1.0)
    } else {
        0.0
    };
    localwayback_core::db::query(
        "UPDATE torrents SET bytes_held = ?, availability_pct = ?, updated_at = ?
         WHERE info_hash = ?",
    )
    .bind(held)
    .bind(pct)
    .bind(now)
    .bind(info_hash)
    .execute(pool)
    .await?;
    Ok(())
}

fn push_filter(query: &mut QueryBuilder, filter: &TorrentFilter) {
    if let Some(source) = &filter.source
        && !source.is_empty()
    {
        query.push(" AND t.source = ").push_bind(source.clone());
    }
    if let Some(state) = &filter.state
        && !state.is_empty()
    {
        query.push(" AND t.state = ").push_bind(state.clone());
    }
    if let Some(kind) = &filter.kind
        && !kind.is_empty()
    {
        query.push(" AND t.kind = ").push_bind(kind.clone());
    }
    match filter.size.as_deref() {
        Some("small") => {
            query
                .push(" AND t.total_bytes < ")
                .push_bind(1_073_741_824i64);
        }
        Some("medium") => {
            query
                .push(" AND t.total_bytes >= ")
                .push_bind(1_073_741_824i64)
                .push(" AND t.total_bytes < ")
                .push_bind(10_737_418_240i64);
        }
        Some("large") => {
            query
                .push(" AND t.total_bytes >= ")
                .push_bind(10_737_418_240i64)
                .push(" AND t.total_bytes < ")
                .push_bind(107_374_182_400i64);
        }
        Some("huge") => {
            query
                .push(" AND t.total_bytes >= ")
                .push_bind(107_374_182_400i64);
        }
        _ => {}
    }
}

pub async fn list(
    pool: &AnyPool,
    filter: &TorrentFilter,
    limit: i64,
    offset: i64,
) -> Result<Vec<TorrentRecord>> {
    let limit = limit.clamp(1, 500);
    let offset = offset.max(0);
    let mut query = QueryBuilder::new("SELECT ");
    query.push(TORRENT_COLUMNS);
    query.push(" FROM torrents t WHERE 1 = 1");
    push_filter(&mut query, filter);
    query
        .push(" ORDER BY t.last_seen_at DESC, t.info_hash LIMIT ")
        .push_bind(limit)
        .push(" OFFSET ")
        .push_bind(offset);
    let rows = query
        .build_query_as::<TorrentRecord>()
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn count(pool: &AnyPool, filter: &TorrentFilter) -> Result<i64> {
    let mut query = QueryBuilder::new("SELECT COUNT(*) FROM torrents t WHERE 1 = 1");
    push_filter(&mut query, filter);
    let count = query.build_query_scalar::<i64>().fetch_one(pool).await?;
    Ok(count)
}

pub async fn stats(pool: &AnyPool) -> Result<TorrentCounts> {
    let row = localwayback_core::db::query_as::<(i64, i64, i64, i64, i64)>(
        "SELECT COUNT(*),
                CAST(COALESCE(SUM(CASE WHEN state = 'indexed' THEN 1 ELSE 0 END), 0) AS BIGINT),
                CAST(COALESCE(SUM(total_bytes), 0) AS BIGINT),
                CAST(COALESCE(SUM(bytes_held), 0) AS BIGINT),
                CAST(COALESCE(SUM(CASE WHEN file_count > 0 THEN 1 ELSE 0 END), 0) AS BIGINT)
         FROM torrents",
    )
    .fetch_one(pool)
    .await?;
    Ok(TorrentCounts {
        torrents: row.0,
        indexed: row.1,
        total_bytes: row.2,
        bytes_held: row.3,
        with_files: row.4,
    })
}

pub async fn facets(pool: &AnyPool) -> Result<TorrentFacets> {
    let sources = localwayback_core::db::query_as::<(String, i64)>(
        "SELECT source, COUNT(*) FROM torrents GROUP BY source ORDER BY COUNT(*) DESC, source",
    )
    .fetch_all(pool)
    .await?;
    let states = localwayback_core::db::query_as::<(String, i64)>(
        "SELECT state, COUNT(*) FROM torrents GROUP BY state ORDER BY COUNT(*) DESC, state",
    )
    .fetch_all(pool)
    .await?;
    let kinds = localwayback_core::db::query_as::<(String, i64)>(
        "SELECT kind, COUNT(*) FROM torrents GROUP BY kind ORDER BY COUNT(*) DESC, kind",
    )
    .fetch_all(pool)
    .await?;
    Ok(TorrentFacets {
        sources,
        states,
        kinds,
    })
}
