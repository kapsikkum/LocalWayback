//! Takedown queue and tombstone workflow.
//!
//! Applying a request is one transaction: every live item that shares the
//! target's primary blob (dedupe makes several rows point at one object) is
//! soft-deleted so every payload route stops resolving it, the notice is
//! stored on each so the page can still explain why the bytes are gone, and
//! the audit row commits with them. Derivatives are keyed by blob but only
//! reachable through a live item, so they stop being served too. Blobs are
//! never deleted. Metadata, tags, collections and provenance stay intact.
//! Rejections keep the payload served and record the decision reason.

use localwayback_core::ids::{new_id, now_ms};
use localwayback_core::repos::{audit, items};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::AnyPool;

use crate::commands;
use crate::error::{AdminError, Result};
use crate::state::AdminState;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct TakedownRecord {
    pub id: String,
    pub target_type: String,
    pub target_id: String,
    pub requester: String,
    pub reason: String,
    pub status: String,
    pub notice: Option<String>,
    pub resolution: Option<String>,
    pub action_json: Option<String>,
    pub applied_at: Option<i64>,
    pub decided_at: Option<i64>,
    pub decided_by: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct NewTakedown {
    #[serde(default = "default_target_type")]
    pub target_type: String,
    pub target_id: String,
    pub requester: String,
    pub reason: String,
    #[serde(default)]
    pub notice: Option<String>,
}

fn default_target_type() -> String {
    "item".to_string()
}

#[derive(Debug, Clone, Serialize)]
pub struct TakedownAction {
    pub id: String,
    pub status: String,
    pub changed: bool,
    pub item_id: String,
    pub notice: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TakedownPreview {
    pub id: String,
    pub target_type: String,
    pub target_id: String,
    pub title: String,
    pub origin: String,
    pub source_ref: Option<String>,
    pub payload_blob: Option<String>,
    pub payload_size_bytes: i64,
    pub payload_served: bool,
    pub derivative_count: i64,
    /// Every item the request will tombstone: the target plus live items that
    /// share its primary blob.
    pub affected_item_ids: Vec<String>,
    pub metadata_retained: bool,
    pub will_remove: Vec<String>,
    pub will_keep: Vec<String>,
    pub notice: String,
}

const TAKEDOWN_COLUMNS: &str = "id, target_type, target_id, requester, reason, status,
     notice, resolution, action_json, applied_at, decided_at, decided_by,
     created_at, updated_at";

/// Record an incoming request. Nothing is hidden until it is applied.
pub async fn create(state: &AdminState, request: &NewTakedown) -> Result<TakedownRecord> {
    state.ensure_enabled()?;
    let target_type = request.target_type.trim();
    if target_type != "item" {
        return Err(AdminError::Invalid(
            "only target_type = \"item\" is supported".to_string(),
        ));
    }
    let target_id = request.target_id.trim();
    if target_id.is_empty() {
        return Err(AdminError::Invalid("target_id is required".to_string()));
    }
    let requester = request.requester.trim();
    if requester.is_empty() {
        return Err(AdminError::Invalid("requester is required".to_string()));
    }
    let reason = request.reason.trim();
    if reason.is_empty() {
        return Err(AdminError::Invalid("reason is required".to_string()));
    }
    let item = items::get(&state.pool, target_id)
        .await?
        .ok_or_else(|| AdminError::NotFound(format!("item {target_id} does not exist")))?;
    if item.deleted_at.is_some() {
        return Err(AdminError::Conflict(format!(
            "item {target_id} is already tombstoned"
        )));
    }

    let id = new_id();
    let now = now_ms();
    let notice = request
        .notice
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    localwayback_core::db::query(
        "INSERT INTO takedowns
             (id, target_type, target_id, requester, reason, status, notice,
              created_at, updated_at)
         VALUES (?, 'item', ?, ?, ?, 'received', ?, ?, ?)",
    )
    .bind(&id)
    .bind(target_id)
    .bind(requester)
    .bind(reason)
    .bind(notice.as_deref())
    .bind(now)
    .bind(now)
    .execute(&state.pool)
    .await?;

    commands::audit_change(
        state,
        "takedown.create",
        "takedown",
        &id,
        serde_json::json!({
            "target_type": "item",
            "target_id": target_id,
            "requester": requester,
        }),
    )
    .await?;
    get(&state.pool, &id).await
}

pub async fn list(pool: &AnyPool, status: Option<&str>, limit: i64) -> Result<Vec<TakedownRecord>> {
    let limit = limit.clamp(1, 500);
    let sql = format!(
        "SELECT {TAKEDOWN_COLUMNS} FROM takedowns
         WHERE (?1 IS NULL OR status = ?1)
         ORDER BY created_at DESC, id DESC LIMIT ?2"
    );
    let rows = localwayback_core::db::query_as::<TakedownRecord>(&sql)
        .bind(status)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn get(pool: &AnyPool, id: &str) -> Result<TakedownRecord> {
    let sql = format!("SELECT {TAKEDOWN_COLUMNS} FROM takedowns WHERE id = ?");
    localwayback_core::db::query_as::<TakedownRecord>(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| AdminError::NotFound(format!("takedown {id}")))
}

/// Describe exactly what applying the request would change.
pub async fn preview(pool: &AnyPool, id: &str) -> Result<TakedownPreview> {
    let takedown = get(pool, id).await?;
    if takedown.target_type != "item" {
        return Err(AdminError::Invalid(
            "only item takedowns have a payload preview".to_string(),
        ));
    }
    let item = items::get(pool, &takedown.target_id)
        .await?
        .ok_or_else(|| AdminError::NotFound(format!("item {}", takedown.target_id)))?;
    let mut conn = pool.acquire().await?;
    let affected_item_ids = affected_ids(&mut conn, &item).await?;
    let mut derivative_count: i64 = 0;
    for affected in &affected_item_ids {
        let count: i64 = localwayback_core::db::query_scalar(
            "SELECT COUNT(*) FROM item_derivatives WHERE item_id = ?",
        )
        .bind(affected)
        .fetch_one(&mut *conn)
        .await?;
        derivative_count += count;
    }
    drop(conn);
    let notice = takedown.notice.clone().unwrap_or_else(default_notice);

    Ok(TakedownPreview {
        id: takedown.id,
        target_type: takedown.target_type,
        target_id: item.id.clone(),
        title: item.title,
        origin: item.origin,
        source_ref: item.source_ref,
        payload_blob: item.primary_blob_hash,
        payload_size_bytes: item.size_bytes.unwrap_or(0),
        payload_served: item.deleted_at.is_none(),
        derivative_count,
        metadata_retained: true,
        will_remove: vec![
            format!(
                "public raw/download responses for {} item(s) sharing this payload",
                affected_item_ids.len()
            ),
            format!("serving of {derivative_count} cached derivative(s)"),
            "search and listing visibility".to_string(),
        ],
        affected_item_ids,
        will_keep: vec![
            "title, description, tags and collections".to_string(),
            "provenance, origin and fixity checks".to_string(),
            "this request and a public tombstone notice".to_string(),
        ],
        notice,
    })
}

/// Items a takedown of `item` touches: the target itself plus every live item
/// whose primary blob is the same object. The target comes first.
async fn affected_ids(
    conn: &mut sqlx::AnyConnection,
    item: &items::ItemRecord,
) -> Result<Vec<String>> {
    let mut ids = vec![item.id.clone()];
    if let Some(hash) = &item.primary_blob_hash {
        let siblings: Vec<String> = localwayback_core::db::query_scalar(
            "SELECT id FROM items
             WHERE primary_blob_hash = ? AND deleted_at IS NULL AND id <> ?
             ORDER BY created_at, id",
        )
        .bind(hash)
        .bind(&item.id)
        .fetch_all(&mut *conn)
        .await?;
        ids.extend(siblings);
    }
    Ok(ids)
}

pub fn default_notice() -> String {
    "Removed at the request of the rights holder. Metadata remains for provenance.".to_string()
}

/// Apply the request: tombstone payload serving, keep metadata.
pub async fn apply(state: &AdminState, id: &str, notice: Option<&str>) -> Result<TakedownAction> {
    state.ensure_enabled()?;
    let takedown = get(&state.pool, id).await?;
    if takedown.status == "applied" {
        let item_id = takedown.target_id;
        return Ok(TakedownAction {
            id: id.to_string(),
            status: takedown.status,
            changed: false,
            item_id,
            notice: takedown.notice,
        });
    }
    if takedown.status == "rejected" {
        return Err(AdminError::Conflict(format!(
            "takedown {id} was rejected; record a new request instead"
        )));
    }
    let item = items::get(&state.pool, &takedown.target_id)
        .await?
        .ok_or_else(|| AdminError::NotFound(format!("item {}", takedown.target_id)))?;
    let notice = notice
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or(takedown.notice.clone())
        .unwrap_or_else(default_notice);
    let now = now_ms();
    let mut tx = localwayback_core::db::begin_write(&state.pool).await?;
    let affected = affected_ids(&mut tx, &item).await?;
    for affected_id in &affected {
        localwayback_core::db::query(
            "UPDATE items
             SET deleted_at = COALESCE(deleted_at, ?), takedown_notice = ?, updated_at = ?
             WHERE id = ?",
        )
        .bind(now)
        .bind(&notice)
        .bind(now)
        .bind(affected_id)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(blob) = item.primary_blob_hash.as_deref() {
        localwayback_core::repos::blocked_blobs::block_tx(
            &mut tx,
            blob,
            &notice,
            Some(id),
            &state.actor,
        )
        .await?;
    }
    let action = serde_json::json!({
        "action": "tombstone_payload",
        "item_id": item.id,
        "item_ids": affected,
        "blob": item.primary_blob_hash,
        "blob_blocked": item.primary_blob_hash.is_some(),
        "metadata_retained": true,
        "notice": notice,
    });
    let updated = localwayback_core::db::query(
        "UPDATE takedowns
         SET status = 'applied', notice = ?, action_json = ?, applied_at = ?,
             decided_at = ?, decided_by = ?, updated_at = ?
         WHERE id = ? AND status IN ('received', 'accepted')",
    )
    .bind(&notice)
    .bind(action.to_string())
    .bind(now)
    .bind(now)
    .bind(&state.actor)
    .bind(now)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 0 {
        tx.rollback().await?;
        return Err(AdminError::Conflict(format!(
            "takedown {id} changed while applying; reload and retry"
        )));
    }
    audit::append_tx(
        &mut tx,
        &state.actor,
        "takedown.apply",
        Some("takedown"),
        Some(id),
        Some(
            &serde_json::json!({
                "item_id": item.id,
                "item_ids": affected,
                "blob": item.primary_blob_hash,
                "notice": notice,
                "payload_served": false,
                "blob_blocked": item.primary_blob_hash.is_some(),
                "metadata_retained": true,
            })
            .to_string(),
        ),
        None,
    )
    .await?;
    tx.commit().await?;

    let detail = serde_json::json!({
        "takedown_id": id,
        "item_id": item.id.clone(),
        "notice": notice.clone(),
    });
    if let Err(err) = localwayback_core::repos::notifications::insert(
        &state.pool,
        "warn",
        "takedown_applied",
        &format!("takedown {id} applied to item {}", item.id),
        Some(&detail),
    )
    .await
    {
        tracing::warn!(takedown = %id, error = %err, "could not write takedown notification");
    }

    Ok(TakedownAction {
        id: id.to_string(),
        status: "applied".to_string(),
        changed: true,
        item_id: item.id,
        notice: Some(notice),
    })
}

/// Hashes that ingest refuses because a takedown removed their payload.
pub async fn list_blocked(
    pool: &AnyPool,
    limit: i64,
) -> Result<Vec<localwayback_core::repos::blocked_blobs::BlockedBlob>> {
    Ok(localwayback_core::repos::blocked_blobs::list(pool, limit).await?)
}

/// Let a blocked BLAKE3 be ingested again. The tombstoned items stay
/// tombstoned; only new uploads are affected.
pub async fn unblock(state: &AdminState, blake3_hex: &str) -> Result<bool> {
    state.ensure_enabled()?;
    let hash = blake3_hex.trim().to_ascii_lowercase();
    if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(AdminError::Invalid(
            "a blocked blob is identified by its 64 character BLAKE3 hex".to_string(),
        ));
    }
    let removed = localwayback_core::repos::blocked_blobs::unblock(&state.pool, &hash).await?;
    if !removed {
        return Err(AdminError::NotFound(format!("blocked blob {hash}")));
    }
    audit::append(
        &state.pool,
        &state.actor,
        "takedown.unblock",
        Some("blob"),
        Some(&hash),
        Some(&serde_json::json!({ "blob": hash }).to_string()),
        None,
    )
    .await?;
    Ok(true)
}

/// Reject a request and keep the payload served.
pub async fn reject(state: &AdminState, id: &str, reason: &str) -> Result<TakedownAction> {
    state.ensure_enabled()?;
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(AdminError::Invalid(
            "a rejection must record a reason".to_string(),
        ));
    }
    let takedown = get(&state.pool, id).await?;
    if takedown.status == "rejected" {
        return Ok(TakedownAction {
            id: id.to_string(),
            status: takedown.status,
            changed: false,
            item_id: takedown.target_id,
            notice: takedown.notice,
        });
    }
    if takedown.status == "applied" {
        return Err(AdminError::Conflict(format!(
            "takedown {id} was already applied"
        )));
    }
    let now = now_ms();
    let updated = localwayback_core::db::query(
        "UPDATE takedowns
         SET status = 'rejected', resolution = ?, decided_at = ?, decided_by = ?,
             updated_at = ?
         WHERE id = ? AND status IN ('received', 'accepted')",
    )
    .bind(reason)
    .bind(now)
    .bind(&state.actor)
    .bind(now)
    .bind(id)
    .execute(&state.pool)
    .await?;
    if updated.rows_affected() == 0 {
        return Err(AdminError::Conflict(format!(
            "takedown {id} changed while rejecting; reload and retry"
        )));
    }
    commands::audit_change(
        state,
        "takedown.reject",
        "takedown",
        id,
        serde_json::json!({
            "item_id": takedown.target_id,
            "reason": reason,
        }),
    )
    .await?;
    Ok(TakedownAction {
        id: id.to_string(),
        status: "rejected".to_string(),
        changed: true,
        item_id: takedown.target_id,
        notice: takedown.notice,
    })
}

/// Parse an action JSON document for display; invalid JSON is shown as none.
pub fn action_value(record: &TakedownRecord) -> Option<Value> {
    record
        .action_json
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
}
