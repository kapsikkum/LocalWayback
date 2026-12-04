//! Job handlers for storage maintenance: tier replication and blob heal.

use std::sync::Arc;

use async_trait::async_trait;
use localwayback_core::domain::ReplicaState;
use localwayback_core::ids::now_ms;
use localwayback_core::jobs::{JobContext, JobHandler, JobOutcome, JobRegistry};
use localwayback_core::repos::{blobs, replicas};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::warn;

use crate::error::StorageError;
use crate::router::StorageRouter;

pub const TIER_REPLICATE: &str = "tier_replicate";
pub const BLOB_HEAL: &str = "blob_heal";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TierReplicatePayload {
    pub blob_hash: String,
    pub target_tier: String,
    #[serde(default)]
    pub source_tier: Option<String>,
    #[serde(default)]
    pub delete_source: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlobHealPayload {
    pub blob_hash: String,
    pub tier: String,
    #[serde(default)]
    pub reason: Option<String>,
}

/// Copies a blob to a target tier using copy → verify → commit → optional
/// delete-source ordering.
pub struct TierReplicateHandler {
    router: Arc<StorageRouter>,
}

impl TierReplicateHandler {
    pub fn new(router: Arc<StorageRouter>) -> Arc<Self> {
        Arc::new(Self { router })
    }
}

#[async_trait]
impl JobHandler for TierReplicateHandler {
    fn kind(&self) -> &'static str {
        TIER_REPLICATE
    }

    async fn run(&self, ctx: &JobContext, payload: Value) -> JobOutcome {
        let payload: TierReplicatePayload = match serde_json::from_value(payload) {
            Ok(payload) => payload,
            Err(err) => {
                return JobOutcome::Fail {
                    error: format!("invalid tier_replicate payload: {err}"),
                };
            }
        };

        if payload.target_tier == payload.source_tier.clone().unwrap_or_default() {
            return JobOutcome::Fail {
                error: "source and target tiers are identical".to_string(),
            };
        }

        let blob = match blobs::get(self.router.pool(), &payload.blob_hash).await {
            Ok(Some(blob)) => blob,
            Ok(None) => {
                return JobOutcome::Fail {
                    error: format!("blob {} is not registered", payload.blob_hash),
                };
            }
            Err(err) => {
                return JobOutcome::Retry {
                    error: format!("database error: {err}"),
                    after: None,
                };
            }
        };

        // Fast path: already present and verified.
        match replicas::get(self.router.pool(), &payload.blob_hash, &payload.target_tier).await {
            Ok(Some(existing)) if existing.state == ReplicaState::Present.as_str() => {
                match self
                    .router
                    .verify_replica(&payload.blob_hash, &payload.target_tier)
                    .await
                {
                    Ok(true) => {
                        return self
                            .maybe_delete_source(&payload, ctx)
                            .await
                            .unwrap_or(JobOutcome::Success);
                    }
                    Ok(false) => {
                        return JobOutcome::Retry {
                            error: "existing target replica failed verification".to_string(),
                            after: None,
                        };
                    }
                    Err(err) => {
                        return JobOutcome::Retry {
                            error: format!("could not verify existing replica: {err}"),
                            after: None,
                        };
                    }
                }
            }
            Ok(_) => {}
            Err(err) => {
                return JobOutcome::Retry {
                    error: format!("database error: {err}"),
                    after: None,
                };
            }
        }

        if ctx.is_cancelled() {
            return JobOutcome::Cancelled;
        }

        ctx.report_progress(&serde_json::json!({
            "phase": "copy",
            "target": payload.target_tier,
        }))
        .await;

        let reader = match self.router.get(&payload.blob_hash, None).await {
            Ok(reader) => reader,
            Err(StorageError::NoReplica(_) | StorageError::ReplicaMissing(_)) => {
                return JobOutcome::Retry {
                    error: "no readable replica to copy from".to_string(),
                    after: None,
                };
            }
            Err(err) => {
                return JobOutcome::Retry {
                    error: format!("could not open source replica: {err}"),
                    after: None,
                };
            }
        };

        let size_hint = u64::try_from(blob.size_bytes).ok();
        if let Err(err) = self
            .router
            .replicate_to_tier(&payload.blob_hash, &payload.target_tier, reader, size_hint)
            .await
        {
            return match err {
                StorageError::DigestMismatch { .. } | StorageError::SizeMismatch { .. } => {
                    JobOutcome::Fail {
                        error: format!("target replica failed digest verification: {err}"),
                    }
                }
                other => JobOutcome::Retry {
                    error: format!("replication failed: {other}"),
                    after: None,
                },
            };
        }

        if ctx.is_cancelled() {
            return JobOutcome::Cancelled;
        }

        ctx.report_progress(&serde_json::json!({
            "phase": "verify",
            "target": payload.target_tier,
        }))
        .await;

        match self
            .router
            .verify_replica(&payload.blob_hash, &payload.target_tier)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                return JobOutcome::Retry {
                    error: "target replica failed read-back verification".to_string(),
                    after: None,
                };
            }
            Err(err) => {
                return JobOutcome::Retry {
                    error: format!("could not verify target replica: {err}"),
                    after: None,
                };
            }
        }

        self.maybe_delete_source(&payload, ctx)
            .await
            .unwrap_or(JobOutcome::Success)
    }
}

impl TierReplicateHandler {
    /// Delete the source only after the target has been committed and verified.
    async fn maybe_delete_source(
        &self,
        payload: &TierReplicatePayload,
        ctx: &JobContext,
    ) -> Option<JobOutcome> {
        if !payload.delete_source {
            return None;
        }
        let source = payload.source_tier.as_deref()?;
        if source == payload.target_tier {
            return None;
        }
        if ctx.is_cancelled() {
            return Some(JobOutcome::Cancelled);
        }
        match self.router.delete_replica(&payload.blob_hash, source).await {
            Ok(()) => None,
            Err(err) => Some(JobOutcome::Retry {
                error: format!("target committed but source deletion failed: {err}"),
                after: None,
            }),
        }
    }
}

/// Repairs a corrupt or missing replica from any healthy replica.
pub struct BlobHealHandler {
    router: Arc<StorageRouter>,
}

impl BlobHealHandler {
    pub fn new(router: Arc<StorageRouter>) -> Arc<Self> {
        Arc::new(Self { router })
    }
}

#[async_trait]
impl JobHandler for BlobHealHandler {
    fn kind(&self) -> &'static str {
        BLOB_HEAL
    }

    async fn run(&self, ctx: &JobContext, payload: Value) -> JobOutcome {
        let payload: BlobHealPayload = match serde_json::from_value(payload) {
            Ok(payload) => payload,
            Err(err) => {
                return JobOutcome::Fail {
                    error: format!("invalid blob_heal payload: {err}"),
                };
            }
        };

        // A healthy replica is a no-op.
        if let Ok(Some(replica)) =
            replicas::get(self.router.pool(), &payload.blob_hash, &payload.tier).await
            && replica.state == ReplicaState::Present.as_str()
            && let Ok(true) = self
                .router
                .verify_replica(&payload.blob_hash, &payload.tier)
                .await
        {
            return JobOutcome::Success;
        }

        if ctx.is_cancelled() {
            return JobOutcome::Cancelled;
        }

        // `get` skips corrupt replicas, so this reads from a healthy tier.
        let reader = match self.router.get(&payload.blob_hash, None).await {
            Ok(reader) => reader,
            Err(StorageError::NoReplica(_) | StorageError::ReplicaMissing(_)) => {
                return JobOutcome::Retry {
                    error: "no healthy replica available to heal from".to_string(),
                    after: None,
                };
            }
            Err(err) => {
                return JobOutcome::Retry {
                    error: format!("could not open healthy replica: {err}"),
                    after: None,
                };
            }
        };

        if let Err(err) = self
            .router
            .replicate_to_tier(&payload.blob_hash, &payload.tier, reader, None)
            .await
        {
            return match err {
                StorageError::DigestMismatch { .. } | StorageError::SizeMismatch { .. } => {
                    JobOutcome::Fail {
                        error: format!("heal source failed digest verification: {err}"),
                    }
                }
                other => JobOutcome::Retry {
                    error: format!("heal failed: {other}"),
                    after: None,
                },
            };
        }

        match self
            .router
            .verify_replica(&payload.blob_hash, &payload.tier)
            .await
        {
            Ok(true) => JobOutcome::Success,
            Ok(false) => JobOutcome::Retry {
                error: "healed replica failed verification".to_string(),
                after: None,
            },
            Err(err) => JobOutcome::Retry {
                error: format!("could not verify healed replica: {err}"),
                after: None,
            },
        }
    }
}

pub const SCRUB_BLOBS: &str = "scrub_blobs";
pub const TIER_MIGRATE: &str = "tier_migrate";
pub const BLOB_GC: &str = "blob_gc";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ScrubPayload {
    pub tier: Option<String>,
    /// Percentage of present replicas to sample. `100` verifies everything.
    pub sample_pct: Option<u8>,
    pub limit: Option<i64>,
    #[serde(default)]
    pub heal: Option<bool>,
}

/// Verify a sample of replicas, mark failures corrupt and enqueue heals.
pub struct ScrubHandler {
    router: Arc<StorageRouter>,
}

impl ScrubHandler {
    pub fn new(router: Arc<StorageRouter>) -> Arc<Self> {
        Arc::new(Self { router })
    }
}

#[async_trait]
impl JobHandler for ScrubHandler {
    fn kind(&self) -> &'static str {
        SCRUB_BLOBS
    }

    async fn run(&self, ctx: &JobContext, payload: Value) -> JobOutcome {
        let payload: ScrubPayload = match serde_json::from_value(payload) {
            Ok(payload) => payload,
            Err(err) => {
                return JobOutcome::Fail {
                    error: format!("invalid scrub_blobs payload: {err}"),
                };
            }
        };
        let pct = payload.sample_pct.unwrap_or(2).min(100);
        let limit = payload.limit.unwrap_or(500).clamp(1, 10_000);
        let heal = payload.heal.unwrap_or(true);

        let candidates =
            match replicas::verify_candidates(self.router.pool(), payload.tier.as_deref(), limit)
                .await
            {
                Ok(candidates) => candidates,
                Err(err) => {
                    return JobOutcome::Retry {
                        error: format!("could not list replicas: {err}"),
                        after: None,
                    };
                }
            };

        let mut checked = 0u64;
        let mut failed = 0u64;
        let mut healed = 0u64;
        for candidate in candidates {
            if ctx.is_cancelled() {
                return JobOutcome::Cancelled;
            }
            if pct < 100 {
                let bucket = u16::from_str_radix(&candidate.blob_hash[..2], 16).unwrap_or(0) % 100;
                if bucket >= u16::from(pct) {
                    continue;
                }
            }
            checked += 1;

            let ok = match self
                .router
                .verify_replica(&candidate.blob_hash, &candidate.tier)
                .await
            {
                Ok(ok) => ok,
                Err(err) => {
                    if let Err(mark_err) = replicas::set_state(
                        self.router.pool(),
                        &candidate.blob_hash,
                        &candidate.tier,
                        ReplicaState::Corrupt,
                        Some(&err.to_string()),
                        now_ms(),
                    )
                    .await
                    {
                        warn!(error = %mark_err, "could not mark replica corrupt");
                    }
                    false
                }
            };

            if !ok {
                failed += 1;
                let detail = serde_json::json!({
                    "blob_hash": candidate.blob_hash.clone(),
                    "tier": candidate.tier.clone(),
                    "job_id": ctx.job.id,
                });
                if let Err(err) = localwayback_core::repos::notifications::insert(
                    self.router.pool(),
                    "error",
                    "integrity_failure",
                    &format!(
                        "scrub verification failed for {} on {}",
                        candidate.blob_hash, candidate.tier
                    ),
                    Some(&detail),
                )
                .await
                {
                    warn!(error = %err, "could not write integrity notification");
                }
                if heal && let Some(enqueuer) = self.router.enqueuer() {
                    let heal_payload = serde_json::json!({
                        "blob_hash": candidate.blob_hash,
                        "tier": candidate.tier,
                        "reason": "scrub verification failed",
                    });
                    match enqueuer.enqueue_job("blob_heal", &heal_payload, 50).await {
                        Ok(_) => healed += 1,
                        Err(err) => {
                            warn!(error = %err, "could not enqueue heal from scrub");
                        }
                    }
                }
            }

            if checked.is_multiple_of(100) {
                ctx.report_progress(&serde_json::json!({
                    "checked": checked,
                    "failed": failed,
                    "heal_jobs": healed,
                }))
                .await;
            }
        }

        ctx.report_progress(&serde_json::json!({
            "checked": checked,
            "failed": failed,
            "heal_jobs": healed,
            "sample_pct": pct,
        }))
        .await;
        JobOutcome::Success
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TierMigratePayload {
    pub source_tier: String,
    pub target_tier: String,
    pub older_than_days: i64,
    #[serde(default = "default_migrate_limit")]
    pub limit: i64,
    #[serde(default)]
    pub delete_source: bool,
}

fn default_migrate_limit() -> i64 {
    100
}

/// Enqueue `tier_replicate` jobs for blobs older than a cutoff.
pub struct TierMigrateHandler {
    router: Arc<StorageRouter>,
}

impl TierMigrateHandler {
    pub fn new(router: Arc<StorageRouter>) -> Arc<Self> {
        Arc::new(Self { router })
    }
}

#[async_trait]
impl JobHandler for TierMigrateHandler {
    fn kind(&self) -> &'static str {
        TIER_MIGRATE
    }

    async fn run(&self, ctx: &JobContext, payload: Value) -> JobOutcome {
        let payload: TierMigratePayload = match serde_json::from_value(payload) {
            Ok(payload) => payload,
            Err(err) => {
                return JobOutcome::Fail {
                    error: format!("invalid tier_migrate payload: {err}"),
                };
            }
        };
        if payload.source_tier == payload.target_tier {
            return JobOutcome::Fail {
                error: "source_tier and target_tier are identical".to_string(),
            };
        }
        let cutoff =
            now_ms().saturating_sub(payload.older_than_days.max(0).saturating_mul(86_400_000));
        let limit = payload.limit.clamp(1, 10_000);

        let candidates = match replicas::present_older_than(
            self.router.pool(),
            &payload.source_tier,
            cutoff,
            limit,
        )
        .await
        {
            Ok(candidates) => candidates,
            Err(err) => {
                return JobOutcome::Retry {
                    error: format!("could not list age candidates: {err}"),
                    after: None,
                };
            }
        };
        let Some(enqueuer) = self.router.enqueuer() else {
            return JobOutcome::Fail {
                error: "tier_migrate needs a job enqueuer".to_string(),
            };
        };

        let mut queued = 0u64;
        for candidate in candidates {
            if ctx.is_cancelled() {
                return JobOutcome::Cancelled;
            }
            if let Ok(Some(existing)) = replicas::get(
                self.router.pool(),
                &candidate.blob_hash,
                &payload.target_tier,
            )
            .await
                && existing.state == ReplicaState::Present.as_str()
            {
                continue;
            }
            let job = serde_json::json!({
                "blob_hash": candidate.blob_hash,
                "target_tier": payload.target_tier,
                "source_tier": payload.source_tier,
                "delete_source": payload.delete_source,
            });
            match enqueuer.enqueue_job("tier_replicate", &job, 5).await {
                Ok(_) => queued += 1,
                Err(err) => {
                    warn!(error = %err, "could not enqueue tier migration");
                }
            }
        }
        ctx.report_progress(&serde_json::json!({"queued": queued}))
            .await;
        JobOutcome::Success
    }
}

/// Optional hook invoked after a blob row is garbage-collected. Preview
/// derivatives live outside the archive tiers and must be removed here.
#[async_trait]
pub trait DerivativePurger: Send + Sync {
    async fn purge_blob(&self, blob_hash: &str);
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BlobGcPayload {
    pub trash_limit: Option<i64>,
}

/// Purge expired trash and drop unreferenced blob rows.
pub struct BlobGcHandler {
    router: Arc<StorageRouter>,
    purger: Option<Arc<dyn DerivativePurger>>,
}

impl BlobGcHandler {
    pub fn new(router: Arc<StorageRouter>) -> Arc<Self> {
        Arc::new(Self {
            router,
            purger: None,
        })
    }

    pub fn with_purger(router: Arc<StorageRouter>, purger: Arc<dyn DerivativePurger>) -> Arc<Self> {
        Arc::new(Self {
            router,
            purger: Some(purger),
        })
    }
}

#[async_trait]
impl JobHandler for BlobGcHandler {
    fn kind(&self) -> &'static str {
        BLOB_GC
    }

    async fn run(&self, ctx: &JobContext, payload: Value) -> JobOutcome {
        let payload: BlobGcPayload = match serde_json::from_value(payload) {
            Ok(payload) => payload,
            Err(err) => {
                return JobOutcome::Fail {
                    error: format!("invalid blob_gc payload: {err}"),
                };
            }
        };
        let purge = match self
            .router
            .purge_trash(payload.trash_limit.unwrap_or(10_000))
            .await
        {
            Ok(report) => report,
            Err(err) => {
                return JobOutcome::Retry {
                    error: format!("trash purge failed: {err}"),
                    after: None,
                };
            }
        };
        let candidates = match blobs::unreferenced_hashes(self.router.pool()).await {
            Ok(candidates) => candidates,
            Err(err) => {
                return JobOutcome::Retry {
                    error: format!("blob gc failed: {err}"),
                    after: None,
                };
            }
        };
        let mut removed_blobs = 0u64;
        for hash in &candidates {
            match blobs::delete_if_unreferenced(self.router.pool(), hash).await {
                Ok(true) => {
                    removed_blobs += 1;
                    if let Some(purger) = &self.purger {
                        purger.purge_blob(hash).await;
                    }
                }
                Ok(false) => {}
                Err(err) => {
                    warn!(blob = %hash, error = %err, "could not delete unreferenced blob");
                }
            }
        }
        ctx.report_progress(&serde_json::json!({
            "trash_examined": purge.examined,
            "trash_purged": purge.purged,
            "trash_failed": purge.failed,
            "blobs_removed": removed_blobs,
        }))
        .await;
        JobOutcome::Success
    }
}

/// Register every storage job handler.
pub fn register_storage_jobs(registry: &mut JobRegistry, router: Arc<StorageRouter>) {
    registry.insert(TierReplicateHandler::new(router.clone()));
    registry.insert(BlobHealHandler::new(router.clone()));
    registry.insert(ScrubHandler::new(router.clone()));
    registry.insert(TierMigrateHandler::new(router.clone()));
    registry.insert(BlobGcHandler::new(router));
}
