//! Job handlers for IA item ingest, CDX ranges and WARC indexing.

use std::sync::Arc;

use async_trait::async_trait;
use localwayback_core::ids::{new_id, now_ms};
use localwayback_core::jobs::{JobContext, JobHandler, JobOutcome, JobRegistry};
use serde::Deserialize;
use serde_json::Value;
use tracing::warn;

use crate::error::IaError;
use crate::service::{CdxRequest, IaService, ItemRequest};

pub const IA_ITEM_INGEST: &str = "ia_item_ingest";
pub const IA_CDX_INGEST: &str = "ia_cdx_ingest";
pub const WARC_INDEX: &str = "warc_index";

pub struct IaItemHandler {
    service: Arc<IaService>,
}

impl IaItemHandler {
    pub fn new(service: Arc<IaService>) -> Arc<Self> {
        Arc::new(Self { service })
    }
}

#[async_trait]
impl JobHandler for IaItemHandler {
    fn kind(&self) -> &'static str {
        IA_ITEM_INGEST
    }

    async fn run(&self, ctx: &JobContext, payload: Value) -> JobOutcome {
        if ctx.is_cancelled() {
            return JobOutcome::Cancelled;
        }
        let request: ItemRequest = match serde_json::from_value(payload) {
            Ok(request) => request,
            Err(err) => {
                return JobOutcome::Fail {
                    error: format!("invalid ia_item_ingest payload: {err}"),
                };
            }
        };
        if request.identifier.trim().is_empty() {
            return JobOutcome::Fail {
                error: "ia_item_ingest requires an identifier".to_string(),
            };
        }
        match self.service.ingest_item(&request).await {
            Ok(report) => {
                ctx.report_progress_unthrottled(&serde_json::json!({
                    "identifier": report.identifier,
                    "downloaded": report.downloaded,
                    "skipped": report.skipped,
                    "verified": report.verified,
                    "quarantined": report.quarantined,
                }))
                .await
                .ok();
                JobOutcome::Success
            }
            Err(err) => retry_or_fail("IA item ingest", err),
        }
    }
}

pub struct IaCdxHandler {
    service: Arc<IaService>,
}

impl IaCdxHandler {
    pub fn new(service: Arc<IaService>) -> Arc<Self> {
        Arc::new(Self { service })
    }
}

#[async_trait]
impl JobHandler for IaCdxHandler {
    fn kind(&self) -> &'static str {
        IA_CDX_INGEST
    }

    async fn run(&self, ctx: &JobContext, payload: Value) -> JobOutcome {
        if ctx.is_cancelled() {
            return JobOutcome::Cancelled;
        }
        let request: CdxRequest = match serde_json::from_value(payload) {
            Ok(request) => request,
            Err(err) => {
                return JobOutcome::Fail {
                    error: format!("invalid ia_cdx_ingest payload: {err}"),
                };
            }
        };
        if request.url_pattern.trim().is_empty() {
            return JobOutcome::Fail {
                error: "ia_cdx_ingest requires a url_pattern".to_string(),
            };
        }
        match self.service.ingest_cdx(&request).await {
            Ok(report) => {
                ctx.report_progress_unthrottled(&serde_json::json!({
                    "rows": report.rows,
                    "inserted": report.inserted,
                    "payloads": report.payloads,
                    "missing_payloads": report.missing_payloads,
                    "rejected": report.rejected,
                    "next_offset": report.next_offset,
                }))
                .await
                .ok();
                if let Some(next_offset) = report.next_offset {
                    let mut continuation = request.clone();
                    continuation.offset = next_offset;
                    if let Err(err) = enqueue_followup(
                        ctx,
                        IA_CDX_INGEST,
                        &serde_json::to_value(&continuation).unwrap_or_default(),
                    )
                    .await
                    {
                        warn!(error = %err, "could not enqueue the next CDX page");
                    }
                }
                JobOutcome::Success
            }
            Err(err) => retry_or_fail("CDX ingest", err),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct WarcIndexPayload {
    pub path: String,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub collection: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

pub struct WarcIndexHandler {
    service: Arc<IaService>,
}

impl WarcIndexHandler {
    pub fn new(service: Arc<IaService>) -> Arc<Self> {
        Arc::new(Self { service })
    }
}

#[async_trait]
impl JobHandler for WarcIndexHandler {
    fn kind(&self) -> &'static str {
        WARC_INDEX
    }

    async fn run(&self, ctx: &JobContext, payload: Value) -> JobOutcome {
        if ctx.is_cancelled() {
            return JobOutcome::Cancelled;
        }
        let payload: WarcIndexPayload = match serde_json::from_value(payload) {
            Ok(payload) => payload,
            Err(err) => {
                return JobOutcome::Fail {
                    error: format!("invalid warc_index payload: {err}"),
                };
            }
        };
        let path = std::path::PathBuf::from(&payload.path);
        let filename = payload
            .filename
            .clone()
            .or_else(|| {
                path.file_name()
                    .map(|name| name.to_string_lossy().to_string())
            })
            .unwrap_or_else(|| "import.warc".to_string());
        match self
            .service
            .import_warc(
                &path,
                &filename,
                payload.collection.as_deref(),
                &payload.tags,
            )
            .await
        {
            Ok(report) => {
                ctx.report_progress_unthrottled(&serde_json::json!({
                    "item_id": report.item_id,
                    "records": report.records,
                    "responses": report.responses,
                }))
                .await
                .ok();
                JobOutcome::Success
            }
            Err(IaError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
                JobOutcome::Fail {
                    error: format!("WARC file not found: {}", payload.path),
                }
            }
            Err(err) => retry_or_fail("WARC index", err),
        }
    }
}

fn retry_or_fail(context: &str, err: IaError) -> JobOutcome {
    match &err {
        IaError::Json(_)
        | IaError::InvalidUrl(_)
        | IaError::Warc(_)
        | IaError::NoFilesSelected { .. } => JobOutcome::Fail {
            error: format!("{context}: {err}"),
        },
        _ => JobOutcome::Retry {
            error: format!("{context}: {err}"),
            after: None,
        },
    }
}

async fn enqueue_followup(
    ctx: &JobContext,
    kind: &str,
    payload: &Value,
) -> Result<(), sqlx::Error> {
    let now = now_ms();
    sqlx::query(
        "INSERT INTO jobs
             (id, kind, payload_json, status, priority, attempts, max_attempts,
              run_after, parent_job_id, created_at, updated_at)
         VALUES (?, ?, ?, 'queued', 30, 0, 5, ?, ?, ?, ?)",
    )
    .bind(new_id())
    .bind(kind)
    .bind(serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string()))
    .bind(now)
    .bind(&ctx.job.id)
    .bind(now)
    .bind(now)
    .execute(ctx.pool())
    .await?;
    Ok(())
}

pub fn register_ia_jobs(registry: &mut JobRegistry, service: Arc<IaService>) {
    registry.insert(IaItemHandler::new(service.clone()));
    registry.insert(IaCdxHandler::new(service.clone()));
    registry.insert(WarcIndexHandler::new(service));
}
