//! Job handlers for storage maintenance: tier replication and blob heal.

use std::sync::Arc;

use async_trait::async_trait;
use localwayback_core::domain::ReplicaState;
use localwayback_core::jobs::{JobContext, JobHandler, JobOutcome, JobRegistry};
use localwayback_core::repos::{blobs, replicas};
use serde::{Deserialize, Serialize};
use serde_json::Value;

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
            Err(StorageError::NoReplica(_)) => {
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
            Err(StorageError::NoReplica(_)) => {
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

/// Register every storage job handler.
pub fn register_storage_jobs(registry: &mut JobRegistry, router: Arc<StorageRouter>) {
    registry.insert(TierReplicateHandler::new(router.clone()));
    registry.insert(BlobHealHandler::new(router));
}
