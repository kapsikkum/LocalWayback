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
pub const CAPTURE_THUMB: &str = "capture_thumb";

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
                if let Some(continuation) = report
                    .next_offset
                    .and_then(|next_offset| cdx_continuation(&request, next_offset))
                    && let Err(err) = enqueue_followup(
                        ctx,
                        IA_CDX_INGEST,
                        &serde_json::to_value(&continuation).unwrap_or_default(),
                    )
                    .await
                {
                    warn!(error = %err, "could not enqueue the next CDX page");
                }
                JobOutcome::Success
            }
            Err(err) => retry_or_fail("CDX ingest", err),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct WarcIndexPayload {
    /// Filesystem path for CLI/fallback imports.
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub collection: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Chunked upload path: stored blob plus owning item.
    #[serde(default)]
    pub upload_id: Option<String>,
    #[serde(default)]
    pub item_id: Option<String>,
    #[serde(default)]
    pub blob_hash: Option<String>,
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
        if let (Some(blob_hash), Some(item_id)) =
            (payload.blob_hash.as_deref(), payload.item_id.as_deref())
        {
            let item = match localwayback_core::repos::items::get(ctx.pool(), item_id).await {
                Ok(Some(item)) => item,
                Ok(None) => {
                    return JobOutcome::Fail {
                        error: format!("WARC item {item_id} no longer exists"),
                    };
                }
                Err(err) => {
                    return JobOutcome::Retry {
                        error: format!("could not load WARC item: {err}"),
                        after: None,
                    };
                }
            };
            if item.deleted_at.is_some() {
                return JobOutcome::Fail {
                    error: format!("WARC item {item_id} was deleted"),
                };
            }
            if item.primary_blob_hash.as_deref() != Some(blob_hash) {
                return JobOutcome::Fail {
                    error: format!("WARC item {item_id} does not point at the job blob"),
                };
            }
            let filename = payload
                .filename
                .clone()
                .unwrap_or_else(|| "import.warc".to_string());
            return match self
                .service
                .index_warc_blob(blob_hash, &filename, item_id)
                .await
            {
                Ok(report) => {
                    ctx.report_progress_unthrottled(&serde_json::json!({
                        "upload_id": payload.upload_id,
                        "item_id": report.item_id,
                        "records": report.records,
                        "responses": report.responses,
                    }))
                    .await
                    .ok();
                    JobOutcome::Success
                }
                Err(err) => retry_or_fail("WARC index", err),
            };
        }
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

/// The follow-up page for a CDX job. `max_captures` is a total cap, so each
/// continuation carries only what is left and the chain ends at zero.
fn cdx_continuation(request: &CdxRequest, next_offset: u64) -> Option<CdxRequest> {
    let mut next = request.clone();
    next.offset = next_offset;
    if let Some(max) = request.max_captures {
        let consumed = next_offset.saturating_sub(request.offset);
        let remaining = max.saturating_sub(consumed);
        if remaining == 0 {
            return None;
        }
        next.max_captures = Some(remaining);
    }
    Some(next)
}

async fn enqueue_followup(
    ctx: &JobContext,
    kind: &str,
    payload: &Value,
) -> Result<(), sqlx::Error> {
    let now = now_ms();
    localwayback_core::db::query(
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

#[derive(Debug, Deserialize)]
struct CaptureThumbPayload {
    capture_id: String,
}

pub struct CaptureThumbHandler {
    previews: Arc<localwayback_preview::PreviewService>,
    router: Arc<localwayback_storage::StorageRouter>,
}

impl CaptureThumbHandler {
    pub fn new(
        previews: Arc<localwayback_preview::PreviewService>,
        router: Arc<localwayback_storage::StorageRouter>,
    ) -> Arc<Self> {
        Arc::new(Self { previews, router })
    }
}

#[async_trait]
impl JobHandler for CaptureThumbHandler {
    fn kind(&self) -> &'static str {
        CAPTURE_THUMB
    }

    async fn run(&self, ctx: &JobContext, payload: Value) -> JobOutcome {
        if ctx.is_cancelled() {
            return JobOutcome::Cancelled;
        }
        let payload: CaptureThumbPayload =
            match serde_json::from_value::<CaptureThumbPayload>(payload) {
                Ok(payload) if !payload.capture_id.trim().is_empty() => payload,
                Ok(_) => {
                    return JobOutcome::Fail {
                        error: "capture_thumb requires a capture_id".to_string(),
                    };
                }
                Err(err) => {
                    return JobOutcome::Fail {
                        error: format!("invalid capture_thumb payload: {err}"),
                    };
                }
            };
        match crate::capture_thumb::process_capture_thumb(
            &self.previews,
            &self.router,
            ctx.pool(),
            &payload.capture_id,
        )
        .await
        {
            Ok(outcome) => {
                ctx.report_progress_unthrottled(&serde_json::json!({
                    "capture_id": payload.capture_id,
                    "title": outcome.title,
                    "thumb": outcome.thumb_blob_hash.is_some(),
                }))
                .await
                .ok();
                JobOutcome::Success
            }
            Err(IaError::Preview(
                localwayback_preview::PreviewError::Busy(_)
                | localwayback_preview::PreviewError::Timeout { .. }
                | localwayback_preview::PreviewError::Io(_),
            )) => JobOutcome::Retry {
                error: "capture thumbnail render was busy or timed out".to_string(),
                after: None,
            },
            Err(err) => retry_or_fail("Capture thumbnail", err),
        }
    }
}

pub fn register_ia_jobs(registry: &mut JobRegistry, service: Arc<IaService>) {
    registry.insert(IaItemHandler::new(service.clone()));
    registry.insert(IaCdxHandler::new(service.clone()));
    registry.insert(WarcIndexHandler::new(service));
}

pub fn register_capture_thumb_job(
    registry: &mut JobRegistry,
    previews: Arc<localwayback_preview::PreviewService>,
    router: Arc<localwayback_storage::StorageRouter>,
) {
    registry.insert(CaptureThumbHandler::new(previews, router));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(offset: u64, max_captures: Option<u64>) -> CdxRequest {
        CdxRequest {
            url_pattern: "https://example.org/".to_string(),
            limit: Some(50),
            offset,
            max_captures,
            ..CdxRequest::default()
        }
    }

    #[test]
    fn cdx_chain_stops_at_the_total_cap() {
        let first = request(0, Some(100));
        assert!(cdx_continuation(&first, 100).is_none());
        let partial = cdx_continuation(&request(0, Some(150)), 100).expect("continues");
        assert_eq!((partial.offset, partial.max_captures), (100, Some(50)));
        assert!(cdx_continuation(&partial, 150).is_none());
    }

    #[test]
    fn uncapped_cdx_chain_keeps_paging() {
        let next = cdx_continuation(&request(0, None), 500).expect("continues");
        assert_eq!((next.offset, next.max_captures), (500, None));
    }
}
