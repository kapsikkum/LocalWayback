//! Mutating admin commands.
//!
//! All commands are idempotent: a second identical call returns the current
//! state instead of creating duplicate work. Every state change appends an
//! `audit_log` row; user administration uses the request principal as actor,
//! everything else uses the single-operator default. The audit write is
//! best-effort only in the sense that its error is propagated, never swallowed.

use crate::users::ACTOR;
use localwayback_core::domain::Origin;
use localwayback_core::ids::now_ms;
use localwayback_core::repos::audit;
use localwayback_core::repos::blobs::{self, NewBlob};
use localwayback_core::repos::items::{self, NewItem};
use localwayback_core::repos::parity::ParitySetRecord;
use localwayback_core::repos::quarantine::{self, QuarantineRecord};
use localwayback_core::repos::replicas;
use localwayback_parity::{CreateRequest, ParityService};
use localwayback_storage::integrity::hash_reader;
use localwayback_storage::key::blob_key;
use serde::Serialize;
use serde_json::json;

use crate::error::{AdminError, Result};
use crate::queries::{self, JobSummary};
use crate::state::AdminState;

#[derive(Debug, Clone, Serialize)]
pub struct JobAction {
    pub id: String,
    pub status: String,
    pub changed: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct JobKindAction {
    pub kind: String,
    pub concurrency: i64,
    pub paused: bool,
    pub changed: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct EnqueuedJob {
    pub job_id: String,
    pub kind: String,
}

/// Response for a parity create (real or dry run).
#[derive(Debug, Clone, Serialize)]
pub struct ParityCreateAction {
    pub dry_run: bool,
    /// Present on a dry run: the shard geometry and cost.
    pub plan: Option<localwayback_parity::ParityPlan>,
    /// Present when the set exists (created now or earlier).
    pub set: Option<ParitySetRecord>,
    pub created: bool,
    pub stored_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct QuarantineAction {
    pub id: String,
    pub action: String,
    pub changed: bool,
}

pub(crate) async fn audit_change(
    state: &AdminState,
    action: &str,
    target_type: &str,
    target_id: &str,
    detail: serde_json::Value,
) -> Result<()> {
    audit_change_as(state, &state.actor, action, target_type, target_id, detail).await
}

/// Append an audit row for a named actor. User administration passes the
/// request principal here so shared deployments can attribute the change.
pub(crate) async fn audit_change_as(
    state: &AdminState,
    actor: &str,
    action: &str,
    target_type: &str,
    target_id: &str,
    detail: serde_json::Value,
) -> Result<()> {
    let actor = if actor.trim().is_empty() {
        ACTOR
    } else {
        actor
    };
    audit::append(
        &state.pool,
        actor,
        action,
        Some(target_type),
        Some(target_id),
        Some(&detail.to_string()),
        None,
    )
    .await?;
    Ok(())
}

/// Requeue a failed/dead/cancelled job. Queued or running jobs are unchanged.
pub async fn retry_job(state: &AdminState, id: &str) -> Result<JobAction> {
    state.ensure_enabled()?;
    let current = queries::job(&state.pool, id).await?;
    if current.status == "running" {
        return Err(AdminError::Conflict(format!(
            "job {id} is running; cancel it before retrying"
        )));
    }
    let now = now_ms();
    let result = localwayback_core::db::query(
        "UPDATE jobs
         SET status = 'queued', attempts = 0, run_after = ?, in_flight_until = NULL,
             locked_by = NULL, locked_at = NULL, last_error = NULL, updated_at = ?
         WHERE id = ? AND status IN ('failed', 'dead', 'cancelled')",
    )
    .bind(now)
    .bind(now)
    .bind(id)
    .execute(&state.pool)
    .await?;
    let changed = result.rows_affected() == 1;
    let status = if changed {
        "queued".to_string()
    } else {
        current.status.clone()
    };
    if changed {
        audit_change(
            state,
            "job.retry",
            "job",
            id,
            json!({"kind": current.kind, "from": current.status}),
        )
        .await?;
    }
    Ok(JobAction {
        id: id.to_string(),
        status,
        changed,
    })
}

/// Cancel a queued or running job. A second call is a no-op.
pub async fn cancel_job(state: &AdminState, id: &str) -> Result<JobAction> {
    state.ensure_enabled()?;
    let current = queries::job(&state.pool, id).await?;
    let result = localwayback_core::db::query(
        "UPDATE jobs SET status = 'cancelled', in_flight_until = NULL,
             locked_by = NULL, updated_at = ?
         WHERE id = ? AND status IN ('queued', 'running')",
    )
    .bind(now_ms())
    .bind(id)
    .execute(&state.pool)
    .await?;
    let changed = result.rows_affected() == 1;
    if changed {
        audit_change(
            state,
            "job.cancel",
            "job",
            id,
            json!({"kind": current.kind, "from": current.status}),
        )
        .await?;
    }
    Ok(JobAction {
        id: id.to_string(),
        status: if changed {
            "cancelled".to_string()
        } else {
            current.status.clone()
        },
        changed,
    })
}

async fn set_kind_concurrency(
    state: &AdminState,
    kind: &str,
    concurrency: i64,
) -> Result<JobKindAction> {
    state.ensure_enabled()?;
    if kind.trim().is_empty() {
        return Err(AdminError::Invalid(
            "job kind must not be empty".to_string(),
        ));
    }
    let current = queries::job_kind_state(&state.pool, kind).await?;
    let active = current.as_ref().map(|value| value.concurrency).unwrap_or(1);
    if active == concurrency {
        return Ok(JobKindAction {
            kind: kind.to_string(),
            concurrency,
            paused: concurrency == 0,
            changed: false,
        });
    }
    localwayback_core::db::query(
        "INSERT INTO job_kind_config (kind, concurrency, updated_at)
         VALUES (?, ?, ?)
         ON CONFLICT (kind) DO UPDATE SET
             concurrency = excluded.concurrency,
             updated_at = excluded.updated_at",
    )
    .bind(kind)
    .bind(concurrency)
    .bind(now_ms())
    .execute(&state.pool)
    .await?;
    audit_change(
        state,
        if concurrency == 0 {
            "job.pause_kind"
        } else {
            "job.resume_kind"
        },
        "job_kind",
        kind,
        json!({"from": active, "to": concurrency}),
    )
    .await?;
    Ok(JobKindAction {
        kind: kind.to_string(),
        concurrency,
        paused: concurrency == 0,
        changed: true,
    })
}

/// Pause a kind by setting concurrency to zero.
pub async fn pause_kind(state: &AdminState, kind: &str) -> Result<JobKindAction> {
    set_kind_concurrency(state, kind, 0).await
}

/// Resume a kind by restoring the concurrency it had before it was paused.
/// The previous value is read from the latest `job.pause_kind` audit row and
/// falls back to one when no earlier value is recorded.
pub async fn resume_kind(state: &AdminState, kind: &str) -> Result<JobKindAction> {
    state.ensure_enabled()?;
    let current = queries::job_kind_state(&state.pool, kind).await?;
    let target = match current.as_ref().map(|value| value.concurrency) {
        Some(concurrency) if concurrency > 0 => concurrency,
        _ => {
            let mut restored = 1;
            for entry in audit::for_target(&state.pool, "job_kind", kind).await? {
                if entry.action != "job.pause_kind" {
                    continue;
                }
                let Some(detail) = entry
                    .detail_json
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                else {
                    continue;
                };
                if let Some(from) = detail.get("from").and_then(serde_json::Value::as_i64)
                    && from > 0
                {
                    restored = from;
                    break;
                }
            }
            restored
        }
    };
    set_kind_concurrency(state, kind, target).await
}

/// Enqueue a scrub. `sample_pct` is clamped to 0..=100.
pub async fn enqueue_scrub(
    state: &AdminState,
    tier: Option<String>,
    sample_pct: Option<u8>,
    limit: Option<i64>,
) -> Result<EnqueuedJob> {
    state.ensure_enabled()?;
    if let Some(pct) = sample_pct
        && pct > 100
    {
        return Err(AdminError::Invalid(
            "sample_pct must be between 0 and 100".to_string(),
        ));
    }
    let queue = state.jobs()?;
    if let Some(name) = tier.as_deref()
        && state
            .storage
            .as_ref()
            .is_some_and(|storage| storage.tier(name).is_err())
    {
        return Err(AdminError::Invalid(format!("unknown tier {name}")));
    }
    let payload = json!({
        "tier": tier,
        "sample_pct": sample_pct,
        "limit": limit.unwrap_or(5000),
        "heal": true,
    });
    let job_id = queue.enqueue("scrub_blobs", &payload, 40).await?;
    audit_change(
        state,
        "integrity.scrub",
        "job",
        &job_id,
        json!({"tier": tier, "sample_pct": sample_pct, "limit": limit}),
    )
    .await?;
    Ok(EnqueuedJob {
        job_id,
        kind: "scrub_blobs".to_string(),
    })
}

/// Enqueue a `doctor` run. The handler always adopts/quarantines (`fix = true`).
pub async fn enqueue_doctor(state: &AdminState) -> Result<EnqueuedJob> {
    state.ensure_enabled()?;
    let queue = state.jobs()?;
    let job_id = queue.enqueue("doctor", &json!({"fix": true}), 30).await?;
    audit_change(
        state,
        "integrity.doctor",
        "job",
        &job_id,
        json!({"fix": true}),
    )
    .await?;
    Ok(EnqueuedJob {
        job_id,
        kind: "doctor".to_string(),
    })
}

/// Enqueue verification for every replica of a blob.
pub async fn enqueue_blob_verify(state: &AdminState, hash: &str) -> Result<EnqueuedJob> {
    state.ensure_enabled()?;
    let blob = queries::resolve_blob(&state.pool, hash).await?;
    let queue = state.jobs()?;
    let job_id = queue
        .enqueue("blob_verify", &json!({"blob_hash": blob.blake3_hex}), 60)
        .await?;
    audit_change(
        state,
        "blob.verify_enqueued",
        "blob",
        &blob.blake3_hex,
        json!({"job_id": job_id}),
    )
    .await?;
    Ok(EnqueuedJob {
        job_id,
        kind: "blob_verify".to_string(),
    })
}

// ---------------------------------------------------------------- parity

/// Build the parity engine from the admin state. The engine audits its own
/// mutations with the actor carried by `state`.
fn parity_service(state: &AdminState) -> Result<ParityService> {
    let router = state.storage()?.clone();
    let config = state.config()?.parity.clone();
    Ok(ParityService::new(config, router))
}

/// Create parity for one blob. `dry_run` returns the geometry without writing.
pub async fn parity_create(
    state: &AdminState,
    blob_hash: &str,
    collection: Option<String>,
    dry_run: bool,
) -> Result<ParityCreateAction> {
    state.ensure_enabled()?;
    let service = parity_service(state)?;
    let request = CreateRequest {
        blob_hash: blob_hash.to_string(),
        collection,
    };
    if dry_run {
        let plan = service.plan(&request).await?;
        return Ok(ParityCreateAction {
            dry_run: true,
            stored_bytes: plan.stored_bytes,
            plan: Some(plan),
            set: None,
            created: false,
        });
    }
    let outcome = service.create(&request, &state.actor).await?;
    Ok(ParityCreateAction {
        dry_run: false,
        plan: None,
        set: Some(outcome.set),
        created: outcome.created,
        stored_bytes: outcome.stored_bytes,
    })
}

/// Re-read every shard of a set. `dry_run` skips the recorded state change.
pub async fn parity_verify(
    state: &AdminState,
    reference: &str,
    dry_run: bool,
) -> Result<localwayback_parity::VerifyReport> {
    state.ensure_enabled()?;
    Ok(parity_service(state)?
        .verify(reference, dry_run, &state.actor)
        .await?)
}

/// Reconstruct lost shards of a set.
pub async fn parity_repair(
    state: &AdminState,
    reference: &str,
    dry_run: bool,
) -> Result<localwayback_parity::RepairReport> {
    state.ensure_enabled()?;
    Ok(parity_service(state)?
        .repair(reference, dry_run, &state.actor)
        .await?)
}

/// Delete the parity set only. The source blob and its replicas are untouched.
pub async fn parity_delete(
    state: &AdminState,
    reference: &str,
) -> Result<localwayback_parity::DeleteReport> {
    state.ensure_enabled()?;
    Ok(parity_service(state)?
        .delete(reference, &state.actor)
        .await?)
}

async fn open_quarantine(state: &AdminState, id: &str) -> Result<QuarantineRecord> {
    let record = quarantine::get(&state.pool, id)
        .await?
        .ok_or_else(|| AdminError::NotFound(format!("quarantine entry {id}")))?;
    Ok(record)
}

/// Adopt a quarantined object after hashing it, mirroring `doctor --fix`.
pub async fn adopt_quarantine(state: &AdminState, id: &str) -> Result<QuarantineAction> {
    state.ensure_enabled()?;
    let record = open_quarantine(state, id).await?;
    if record.resolved_at.is_some() {
        return Ok(QuarantineAction {
            id: id.to_string(),
            action: record.action.unwrap_or_else(|| "resolved".to_string()),
            changed: false,
        });
    }
    let storage = state.storage()?;
    let runtime = storage.tier(&record.tier)?;
    let reader = runtime
        .backend
        .get_stream(&record.quarantine_key, None)
        .await?;
    let digests = hash_reader(reader).await?;
    let backend_key = blob_key(&digests.blake3_hex)?;
    runtime
        .backend
        .move_object(&record.quarantine_key, &backend_key)
        .await?;

    let now = now_ms();
    blobs::upsert(
        &state.pool,
        &NewBlob {
            blake3_hex: digests.blake3_hex.clone(),
            sha256_hex: digests.sha256_hex.clone(),
            size_bytes: digests.bytes,
            mime: None,
            media_kind: "other".to_string(),
            format_id: None,
        },
        now,
    )
    .await?;
    replicas::upsert_present(
        &state.pool,
        &digests.blake3_hex,
        &record.tier,
        &backend_key,
        digests.bytes,
        now,
    )
    .await?;
    if items::find_by_blob(&state.pool, &digests.blake3_hex)
        .await?
        .is_empty()
    {
        let basename = record
            .backend_key
            .rsplit('/')
            .next()
            .unwrap_or("object")
            .to_string();
        let item = NewItem {
            primary_blob_hash: Some(digests.blake3_hex.clone()),
            size_bytes: i64::try_from(digests.bytes).ok(),
            media_kind: Some("other".to_string()),
            source_path: Some(backend_key.clone()),
            provenance_json: Some(
                json!({
                    "adopted_by": state.actor,
                    "quarantine_id": id,
                    "tier": record.tier,
                })
                .to_string(),
            ),
            ..NewItem::new(
                format!("Adopted {basename}"),
                "manual",
                Origin::Manual.as_str(),
            )
        };
        items::insert(&state.pool, &item).await?;
    }
    let changed = quarantine::resolve(&state.pool, id, "adopt", now).await?;
    if changed {
        audit_change(
            state,
            "integrity.quarantine.adopt",
            "blob",
            &digests.blake3_hex,
            json!({"quarantine_id": id, "tier": record.tier, "bytes": digests.bytes}),
        )
        .await?;
    }
    Ok(QuarantineAction {
        id: id.to_string(),
        action: "adopt".to_string(),
        changed,
    })
}

/// Purge a quarantined object permanently.
pub async fn purge_quarantine(state: &AdminState, id: &str) -> Result<QuarantineAction> {
    state.ensure_enabled()?;
    let record = open_quarantine(state, id).await?;
    if record.resolved_at.is_some() {
        return Ok(QuarantineAction {
            id: id.to_string(),
            action: record.action.unwrap_or_else(|| "resolved".to_string()),
            changed: false,
        });
    }
    let storage = state.storage()?;
    let runtime = storage.tier(&record.tier)?;
    runtime.backend.delete(&record.quarantine_key).await?;
    let now = now_ms();
    let changed = quarantine::resolve(&state.pool, id, "purge", now).await?;
    if changed {
        audit_change(
            state,
            "integrity.quarantine.purge",
            "storage_key",
            &record.backend_key,
            json!({"quarantine_id": id, "tier": record.tier}),
        )
        .await?;
    }
    Ok(QuarantineAction {
        id: id.to_string(),
        action: "purge".to_string(),
        changed,
    })
}

/// Job list page for callers that only have an id.
pub async fn job_summary(state: &AdminState, id: &str) -> Result<JobSummary> {
    let detail = queries::job_detail(&state.pool, id).await?;
    Ok(detail.job)
}
