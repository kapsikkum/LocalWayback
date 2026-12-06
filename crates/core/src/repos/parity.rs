//! PAR2-style parity set metadata (§6.5).
//!
//! This module owns the `parity_sets` / `parity_shards` rows. It never touches
//! blob bytes and never changes `blobs` or `blob_replicas`: the engine in
//! `localwayback-parity` reads and writes shards through the storage router and
//! records the outcome here.

use serde::Serialize;
use sqlx::AnyPool;

use crate::db::DbBool;
use crate::domain::ParityState;
use crate::error::Result;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ParitySetRecord {
    pub id: String,
    pub blob_hash: String,
    pub collection_id: Option<String>,
    pub data_shards: i64,
    pub parity_shards: i64,
    pub shard_bytes: i64,
    pub total_bytes: i64,
    pub state: String,
    pub created_at: i64,
    pub updated_at: i64,
}

impl ParitySetRecord {
    /// Parsed lifecycle state.
    pub fn parity_state(&self) -> Result<ParityState> {
        self.state.parse()
    }
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ParityShardRecord {
    pub id: String,
    pub set_id: String,
    pub shard_index: i64,
    pub is_parity: DbBool,
    pub size: i64,
    pub blob_hash: String,
    pub created_at: i64,
}

/// A set to insert. `state` always starts as `creating`.
#[derive(Debug, Clone)]
pub struct NewParitySet {
    pub id: String,
    pub blob_hash: String,
    pub collection_id: Option<String>,
    pub data_shards: usize,
    pub parity_shards: usize,
    pub shard_bytes: u64,
    pub total_bytes: u64,
}

/// A shard row to insert.
#[derive(Debug, Clone)]
pub struct NewParityShard {
    pub id: String,
    pub shard_index: usize,
    pub is_parity: DbBool,
    pub size: u64,
    pub blob_hash: String,
}

const SET_COLUMNS: &str = "id, blob_hash, collection_id, data_shards, parity_shards,
     shard_bytes, total_bytes, state, created_at, updated_at";

const SHARD_COLUMNS: &str = "id, set_id, shard_index, is_parity, size, blob_hash, created_at";

fn to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

pub async fn insert_set(pool: &AnyPool, set: &NewParitySet, now: i64) -> Result<()> {
    crate::db::query(
        "INSERT INTO parity_sets
             (id, blob_hash, collection_id, data_shards, parity_shards,
              shard_bytes, total_bytes, state, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, 'creating', ?, ?)",
    )
    .bind(&set.id)
    .bind(&set.blob_hash)
    .bind(set.collection_id.as_deref())
    .bind(to_i64(set.data_shards as u64))
    .bind(to_i64(set.parity_shards as u64))
    .bind(to_i64(set.shard_bytes))
    .bind(to_i64(set.total_bytes))
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn get(pool: &AnyPool, id: &str) -> Result<Option<ParitySetRecord>> {
    let row = crate::db::query_as::<ParitySetRecord>(&format!(
        "SELECT {SET_COLUMNS} FROM parity_sets WHERE id = ?"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn for_blob(pool: &AnyPool, blob_hash: &str) -> Result<Option<ParitySetRecord>> {
    let row = crate::db::query_as::<ParitySetRecord>(&format!(
        "SELECT {SET_COLUMNS} FROM parity_sets WHERE blob_hash = ?"
    ))
    .bind(blob_hash)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Newest first, capped by `limit`.
pub async fn list(pool: &AnyPool, limit: i64) -> Result<Vec<ParitySetRecord>> {
    let rows = crate::db::query_as::<ParitySetRecord>(&format!(
        "SELECT {SET_COLUMNS} FROM parity_sets
         ORDER BY updated_at DESC, id DESC LIMIT ?"
    ))
    .bind(limit.clamp(1, 1_000))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn shards(pool: &AnyPool, set_id: &str) -> Result<Vec<ParityShardRecord>> {
    let rows = crate::db::query_as::<ParityShardRecord>(&format!(
        "SELECT {SHARD_COLUMNS} FROM parity_shards
         WHERE set_id = ? ORDER BY shard_index ASC"
    ))
    .bind(set_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn insert_shard(
    pool: &AnyPool,
    set_id: &str,
    shard: &NewParityShard,
    now: i64,
) -> Result<()> {
    crate::db::query(
        "INSERT INTO parity_shards
             (id, set_id, shard_index, is_parity, size, blob_hash, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (set_id, shard_index) DO UPDATE SET
             is_parity = excluded.is_parity,
             size = excluded.size,
             blob_hash = excluded.blob_hash",
    )
    .bind(&shard.id)
    .bind(set_id)
    .bind(to_i64(shard.shard_index as u64))
    .bind(shard.is_parity)
    .bind(to_i64(shard.size))
    .bind(&shard.blob_hash)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Replace the recorded content hash of one shard after a repair.
pub async fn set_shard_hash(
    pool: &AnyPool,
    set_id: &str,
    shard_index: usize,
    blob_hash: &str,
    size: u64,
) -> Result<()> {
    crate::db::query(
        "UPDATE parity_shards SET blob_hash = ?, size = ?
         WHERE set_id = ? AND shard_index = ?",
    )
    .bind(blob_hash)
    .bind(to_i64(size))
    .bind(set_id)
    .bind(to_i64(shard_index as u64))
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_state(pool: &AnyPool, id: &str, state: ParityState, now: i64) -> Result<()> {
    crate::db::query("UPDATE parity_sets SET state = ?, updated_at = ? WHERE id = ?")
        .bind(state.as_str())
        .bind(now)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Delete a set and its shard rows. Returns the content hashes that were
/// referenced by the deleted shards so the caller can release unreferenced
/// shard blobs.
pub async fn delete(pool: &AnyPool, id: &str) -> Result<Vec<String>> {
    let hashes: Vec<String> =
        crate::db::query_scalar("SELECT DISTINCT blob_hash FROM parity_shards WHERE set_id = ?")
            .bind(id)
            .fetch_all(pool)
            .await?;
    crate::db::query("DELETE FROM parity_shards WHERE set_id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    crate::db::query("DELETE FROM parity_sets WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(hashes)
}

/// True when `blob_hash` is still claimed by anything other than shard rows of
/// `exclude_set`: an item, trash, or another parity set.
pub async fn hash_referenced_elsewhere(
    pool: &AnyPool,
    blob_hash: &str,
    exclude_set: &str,
) -> Result<bool> {
    let referenced: i64 = crate::db::query_scalar(
        "SELECT
             (SELECT COUNT(*) FROM items WHERE primary_blob_hash = ?1)
           + (SELECT COUNT(*) FROM trash WHERE blob_hash = ?1 AND purged_at IS NULL)
           + (SELECT COUNT(*) FROM parity_shards
              WHERE blob_hash = ?1 AND set_id <> ?2)
           + (SELECT COUNT(*) FROM item_derivatives WHERE blob_hash = ?1)
           + (SELECT COUNT(*) FROM web_captures
              WHERE payload_blob_hash = ?1 OR warc_blob_hash = ?1)
           + (SELECT COUNT(*) FROM warc_imports WHERE blob_hash = ?1)
           + (SELECT COUNT(*) FROM git_repo_snapshots WHERE bundle_blob_hash = ?1)
           + (SELECT COUNT(*) FROM git_thread_attachments WHERE blob_hash = ?1)
           + (SELECT COUNT(*) FROM torrents WHERE torrent_blob_hash = ?1)
           + (SELECT COUNT(*) FROM torrent_files WHERE blob_hash = ?1)",
    )
    .bind(blob_hash)
    .bind(exclude_set)
    .fetch_one(pool)
    .await?;
    Ok(referenced > 0)
}

/// Shard content hashes a set depends on.
pub async fn shard_hashes(pool: &AnyPool, set_id: &str) -> Result<Vec<String>> {
    let rows: Vec<String> =
        crate::db::query_scalar("SELECT DISTINCT blob_hash FROM parity_shards WHERE set_id = ?")
            .bind(set_id)
            .fetch_all(pool)
            .await?;
    Ok(rows)
}

/// A set plus the number of shard rows currently recorded for it, for list
/// views that must not issue a query per row.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ParitySetSummary {
    pub id: String,
    pub blob_hash: String,
    pub collection_id: Option<String>,
    pub data_shards: i64,
    pub parity_shards: i64,
    pub shard_bytes: i64,
    pub total_bytes: i64,
    pub state: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub shard_rows: i64,
}

pub async fn list_with_counts(pool: &AnyPool, limit: i64) -> Result<Vec<ParitySetSummary>> {
    let rows = crate::db::query_as::<ParitySetSummary>(
        "SELECT s.id, s.blob_hash, s.collection_id, s.data_shards, s.parity_shards,
                s.shard_bytes, s.total_bytes, s.state, s.created_at, s.updated_at,
                (SELECT COUNT(*) FROM parity_shards p WHERE p.set_id = s.id) AS shard_rows
         FROM parity_sets s
         ORDER BY s.updated_at DESC, s.id DESC
         LIMIT ?",
    )
    .bind(limit.clamp(1, 1_000))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}
