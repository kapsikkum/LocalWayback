//! Multi-table ingest transactions.

use sqlx::AnyPool;

use crate::error::Result;
use crate::ids::now_ms;
use crate::repos::blobs::{self, NewBlob};
use crate::repos::items::{self, NewItem};
use crate::repos::{collections, replicas, tags};
use crate::search;

/// One blob, its replicas and the metadata that must commit together.
pub struct IngestRows<'a> {
    pub blob: &'a NewBlob,
    pub replicas: &'a [(String, String, u64)],
    pub item: &'a NewItem,
    pub tags: &'a [String],
    pub collection_id: Option<&'a str>,
    /// When set, mark the upload complete in the same transaction (idempotent
    /// completion: the item exists only if the upload row reaches `complete`).
    pub upload_id: Option<&'a str>,
}

/// Insert blob metadata, replicas and the item (plus tags and collection link)
/// in a single transaction.
///
/// File placement has already happened before this call; if the transaction
/// fails, the caller can treat the placed objects as orphans for `doctor`.
pub async fn persist(pool: &AnyPool, rows: &IngestRows<'_>) -> Result<String> {
    let now = now_ms();
    let mut tx = crate::db::begin_write(pool).await?;

    blobs::upsert_tx(&mut tx, rows.blob, now).await?;
    for (tier, key, bytes) in rows.replicas {
        replicas::upsert_present_tx(&mut tx, &rows.blob.blake3_hex, tier, key, *bytes, now).await?;
    }

    let item_id = items::insert_tx(&mut tx, rows.item).await?;

    for tag in rows.tags {
        let (namespace, value) = tags::split_tag(tag);
        let tag_id = tags::ensure_tx(&mut tx, namespace, value).await?;
        tags::attach_item_tx(&mut tx, &item_id, &tag_id).await?;
    }

    if let Some(collection_id) = rows.collection_id {
        collections::attach_item_tx(&mut tx, &item_id, collection_id).await?;
    }

    if let Some(upload_id) = rows.upload_id {
        let updated = crate::db::query(
            "UPDATE uploads
             SET state = 'complete', item_id = ?, error = NULL, updated_at = ?
             WHERE id = ? AND state = 'completing'",
        )
        .bind(&item_id)
        .bind(now)
        .bind(upload_id)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() != 1 {
            tx.rollback().await?;
            return Err(crate::error::CoreError::Conflict(format!(
                "upload {upload_id} was completed or aborted concurrently"
            )));
        }
    }

    tx.commit().await?;

    // The insert trigger indexed the base fields; this refresh folds in tags
    // and collection names now that the links are committed.
    search::refresh_item(pool, &item_id).await?;
    Ok(item_id)
}
