//! Durable jobs for the parity engine.
//!
//! `parity_create`, `parity_verify` and `parity_repair` all accept a
//! `dry_run` flag. A disabled `[parity]` section fails the create/repair job
//! with the exact configuration key to change; it never retries forever.

use std::sync::Arc;

use async_trait::async_trait;
use localwayback_core::jobs::{JobContext, JobHandler, JobOutcome, JobRegistry};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::info;

use crate::error::ParityError;
use crate::service::{CreateRequest, ParityService};

pub const PARITY_CREATE: &str = "parity_create";
pub const PARITY_VERIFY: &str = "parity_verify";
pub const PARITY_REPAIR: &str = "parity_repair";

#[derive(Debug, Clone, Deserialize)]
pub struct ParityCreatePayload {
    /// Full or unique-prefix BLAKE3 hash of the blob to protect.
    pub blob_hash: String,
    #[serde(default)]
    pub collection: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ParityTargetPayload {
    /// Set id or blob hash. `set_id` / `blob_hash` are accepted as aliases.
    #[serde(alias = "set_id", alias = "blob_hash")]
    pub reference: String,
    #[serde(default)]
    pub dry_run: bool,
}

fn terminal_or_retry(err: &ParityError) -> JobOutcome {
    let message = err.to_string();
    if err.is_transient() {
        JobOutcome::Retry {
            error: message,
            after: None,
        }
    } else {
        JobOutcome::Fail { error: message }
    }
}

/// Create a parity set for one blob.
pub struct ParityCreateHandler {
    service: Arc<ParityService>,
}

impl ParityCreateHandler {
    pub fn new(service: Arc<ParityService>) -> Arc<Self> {
        Arc::new(Self { service })
    }
}

#[async_trait]
impl JobHandler for ParityCreateHandler {
    fn kind(&self) -> &'static str {
        PARITY_CREATE
    }

    async fn run(&self, ctx: &JobContext, payload: Value) -> JobOutcome {
        let payload: ParityCreatePayload = match serde_json::from_value(payload) {
            Ok(payload) => payload,
            Err(err) => {
                return JobOutcome::Fail {
                    error: format!("invalid parity_create payload: {err}"),
                };
            }
        };
        if !self.service.enabled() {
            return JobOutcome::Fail {
                error: "parity is disabled; set parity.enabled = true in config.toml".to_string(),
            };
        }
        if ctx.is_cancelled() {
            return JobOutcome::Cancelled;
        }

        let request = CreateRequest {
            blob_hash: payload.blob_hash.clone(),
            collection: payload.collection.clone(),
        };
        if payload.dry_run {
            return match self.service.plan(&request).await {
                Ok(plan) => {
                    ctx.report_progress(&json!({"dry_run": true, "plan": plan}))
                        .await;
                    JobOutcome::Success
                }
                Err(err) => terminal_or_retry(&err),
            };
        }

        ctx.report_progress(&json!({"phase": "reading", "blob_hash": payload.blob_hash}))
            .await;
        match self.service.create(&request, "job").await {
            Ok(outcome) => {
                ctx.report_progress(&json!({
                    "set_id": outcome.set.id,
                    "state": outcome.set.state,
                    "created": outcome.created,
                    "stored_bytes": outcome.stored_bytes,
                }))
                .await;
                info!(set = %outcome.set.id, created = outcome.created, "parity_create finished");
                JobOutcome::Success
            }
            Err(err) => terminal_or_retry(&err),
        }
    }
}

/// Re-read every shard of one set and record the verdict.
pub struct ParityVerifyHandler {
    service: Arc<ParityService>,
}

impl ParityVerifyHandler {
    pub fn new(service: Arc<ParityService>) -> Arc<Self> {
        Arc::new(Self { service })
    }
}

#[async_trait]
impl JobHandler for ParityVerifyHandler {
    fn kind(&self) -> &'static str {
        PARITY_VERIFY
    }

    async fn run(&self, ctx: &JobContext, payload: Value) -> JobOutcome {
        let payload: ParityTargetPayload = match serde_json::from_value(payload) {
            Ok(payload) => payload,
            Err(err) => {
                return JobOutcome::Fail {
                    error: format!("invalid parity_verify payload: {err}"),
                };
            }
        };
        if !self.service.enabled() {
            return JobOutcome::Fail {
                error: "parity is disabled; set parity.enabled = true in config.toml".to_string(),
            };
        }
        if ctx.is_cancelled() {
            return JobOutcome::Cancelled;
        }
        match self
            .service
            .verify(&payload.reference, payload.dry_run, "job")
            .await
        {
            Ok(report) => {
                ctx.report_progress(&json!({
                    "set_id": report.set_id,
                    "state": report.state.as_str(),
                    "present": report.present,
                    "lost": report.lost,
                    "repairable": report.repairable,
                }))
                .await;
                JobOutcome::Success
            }
            Err(err) => terminal_or_retry(&err),
        }
    }
}

/// Reconstruct lost shards from surviving ones.
pub struct ParityRepairHandler {
    service: Arc<ParityService>,
}

impl ParityRepairHandler {
    pub fn new(service: Arc<ParityService>) -> Arc<Self> {
        Arc::new(Self { service })
    }
}

#[async_trait]
impl JobHandler for ParityRepairHandler {
    fn kind(&self) -> &'static str {
        PARITY_REPAIR
    }

    async fn run(&self, ctx: &JobContext, payload: Value) -> JobOutcome {
        let payload: ParityTargetPayload = match serde_json::from_value(payload) {
            Ok(payload) => payload,
            Err(err) => {
                return JobOutcome::Fail {
                    error: format!("invalid parity_repair payload: {err}"),
                };
            }
        };
        if !self.service.enabled() {
            return JobOutcome::Fail {
                error: "parity is disabled; set parity.enabled = true in config.toml".to_string(),
            };
        }
        if ctx.is_cancelled() {
            return JobOutcome::Cancelled;
        }
        match self
            .service
            .repair(&payload.reference, payload.dry_run, "job")
            .await
        {
            Ok(report) => {
                ctx.report_progress(&json!({
                    "set_id": report.set_id,
                    "state": report.state.as_str(),
                    "lost": report.lost,
                    "rebuilt_shards": report.rebuilt_shards.len(),
                    "source_restored": report.source_restored,
                    "dry_run": report.dry_run,
                }))
                .await;
                JobOutcome::Success
            }
            Err(err) => terminal_or_retry(&err),
        }
    }
}

/// Register every parity job handler.
pub fn register_parity_jobs(registry: &mut JobRegistry, service: Arc<ParityService>) {
    registry.insert(ParityCreateHandler::new(service.clone()));
    registry.insert(ParityVerifyHandler::new(service.clone()));
    registry.insert(ParityRepairHandler::new(service));
}
