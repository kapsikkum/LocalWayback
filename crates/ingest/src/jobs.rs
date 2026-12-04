//! Ingest-related job handlers.

use std::sync::Arc;

use async_trait::async_trait;
use localwayback_core::jobs::{JobContext, JobHandler, JobOutcome, JobRegistry};
use serde_json::Value;

use crate::service::IngestService;

pub const UPLOAD_SWEEP: &str = "upload_sweep";

pub struct UploadSweepHandler {
    service: Arc<IngestService>,
}

impl UploadSweepHandler {
    pub fn new(service: Arc<IngestService>) -> Arc<Self> {
        Arc::new(Self { service })
    }
}

#[async_trait]
impl JobHandler for UploadSweepHandler {
    fn kind(&self) -> &'static str {
        UPLOAD_SWEEP
    }

    async fn run(&self, ctx: &JobContext, _payload: Value) -> JobOutcome {
        if ctx.is_cancelled() {
            return JobOutcome::Cancelled;
        }
        match self.service.sweep_uploads().await {
            Ok(report) => {
                ctx.report_progress(&serde_json::json!({
                    "examined": report.examined,
                    "expired": report.expired,
                    "removed_files": report.removed_files,
                    "errors": report.errors,
                }))
                .await;
                JobOutcome::Success
            }
            Err(err) => JobOutcome::Retry {
                error: format!("upload sweep failed: {err}"),
                after: None,
            },
        }
    }
}

pub fn register_ingest_jobs(registry: &mut JobRegistry, service: Arc<IngestService>) {
    registry.insert(UploadSweepHandler::new(service));
}
