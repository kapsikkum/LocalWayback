//! Preview render jobs and the blob-GC derivative purge hook.

use std::sync::Arc;

use async_trait::async_trait;
use localwayback_core::Access;
use localwayback_core::jobs::{JobContext, JobHandler, JobOutcome, JobRegistry};
use localwayback_core::repos::{blobs, items};
use localwayback_preview::{
    BlobReader, Kind, PreviewError, PreviewRequest, PreviewService, api_kind, text_candidates,
};
use localwayback_storage::StorageRouter;
use localwayback_storage::jobs::DerivativePurger;
use serde::Deserialize;
use serde_json::Value;
use sqlx::AnyPool;
use tracing::warn;

pub const PREVIEW_RENDER: &str = "preview_render";

#[derive(Debug, Clone, Deserialize)]
pub struct PreviewRenderPayload {
    pub item_id: String,
    pub blob_hash: String,
    #[serde(default)]
    pub kind: Option<String>,
}

pub struct PreviewRenderHandler {
    previews: Arc<PreviewService>,
    pool: AnyPool,
    router: Arc<StorageRouter>,
}

impl PreviewRenderHandler {
    pub fn new(
        previews: Arc<PreviewService>,
        pool: AnyPool,
        router: Arc<StorageRouter>,
    ) -> Arc<Self> {
        Arc::new(Self {
            previews,
            pool,
            router,
        })
    }
}

async fn cached_any(
    previews: &PreviewService,
    blob_hash: &str,
    kinds: &[Kind],
) -> Result<Option<Kind>, PreviewError> {
    for kind in kinds {
        if previews.cached(blob_hash, *kind).await?.is_some() {
            return Ok(Some(*kind));
        }
    }
    Ok(None)
}

fn candidates(kind: Option<&str>) -> Vec<Kind> {
    match kind {
        Some("text") => text_candidates().to_vec(),
        Some(name) => api_kind(name).into_iter().collect(),
        None => Vec::new(),
    }
}

#[async_trait]
impl JobHandler for PreviewRenderHandler {
    fn kind(&self) -> &'static str {
        PREVIEW_RENDER
    }

    async fn run(&self, ctx: &JobContext, payload: Value) -> JobOutcome {
        if ctx.is_cancelled() {
            return JobOutcome::Cancelled;
        }
        let payload: PreviewRenderPayload = match serde_json::from_value(payload) {
            Ok(payload) => payload,
            Err(err) => {
                return JobOutcome::Fail {
                    error: format!("invalid preview_render payload: {err}"),
                };
            }
        };

        let item = match items::get_visible(&self.pool, &payload.item_id, Access::PRIVILEGED).await
        {
            Ok(Some(item)) => item,
            Ok(None) => return JobOutcome::Success,
            Err(err) => {
                return JobOutcome::Retry {
                    error: format!("preview item lookup failed: {err}"),
                    after: None,
                };
            }
        };
        let Some(blob_hash) = item.primary_blob_hash.clone() else {
            return JobOutcome::Success;
        };
        if blob_hash != payload.blob_hash {
            warn!(
                item = %payload.item_id,
                payload_hash = %payload.blob_hash,
                item_hash = %blob_hash,
                "preview payload hash is stale; using the item row"
            );
        }

        match cached_any(
            &self.previews,
            &blob_hash,
            &candidates(payload.kind.as_deref()),
        )
        .await
        {
            Ok(Some(_)) => return JobOutcome::Success,
            Ok(None) => {}
            Err(err) => {
                return JobOutcome::Retry {
                    error: format!("preview cache lookup failed: {err}"),
                    after: None,
                };
            }
        }

        let blob = match blobs::get(&self.pool, &blob_hash).await {
            Ok(Some(blob)) => blob,
            Ok(None) => return JobOutcome::Success,
            Err(err) => {
                return JobOutcome::Retry {
                    error: format!("preview blob lookup failed: {err}"),
                    after: None,
                };
            }
        };

        let reader = match self.router.get(&blob_hash, None).await {
            Ok(reader) => reader,
            Err(localwayback_storage::StorageError::NotFound(_)) => return JobOutcome::Success,
            Err(
                localwayback_storage::StorageError::NoReplica(_)
                | localwayback_storage::StorageError::ReplicaMissing(_),
            ) => {
                return JobOutcome::Retry {
                    error: "no readable replica for preview".to_string(),
                    after: None,
                };
            }
            Err(err) => {
                return JobOutcome::Retry {
                    error: format!("preview read failed: {err}"),
                    after: None,
                };
            }
        };

        let mime = item
            .mime
            .as_deref()
            .or(blob.mime.as_deref())
            .unwrap_or("application/octet-stream");
        let media_kind = item
            .media_kind
            .as_deref()
            .or(Some(blob.media_kind.as_str()))
            .unwrap_or("other");
        let filename = item.original_filename.as_deref();
        let size = u64::try_from(blob.size_bytes).unwrap_or(0);
        let request = PreviewRequest {
            blob_hash: &blob_hash,
            mime,
            media_kind,
            filename,
            size,
        };

        match self
            .previews
            .render(&request, BlobReader::new(reader))
            .await
        {
            Ok(records) => {
                ctx.report_progress(&serde_json::json!({
                    "blob_hash": blob_hash,
                    "records": records.len(),
                }))
                .await;
                JobOutcome::Success
            }
            Err(
                err @ (PreviewError::Busy(_) | PreviewError::Timeout { .. } | PreviewError::Io(_)),
            ) => JobOutcome::Retry {
                error: err.to_string(),
                after: None,
            },
            Err(err) => {
                mark_failed_kinds(
                    &self.previews,
                    &blob_hash,
                    &candidates(payload.kind.as_deref()),
                )
                .await;
                JobOutcome::Fail {
                    error: err.to_string(),
                }
            }
        }
    }
}

async fn mark_failed_kinds(previews: &PreviewService, blob_hash: &str, kinds: &[Kind]) {
    for kind in kinds {
        previews.mark_failed(blob_hash, *kind).await;
    }
}

/// Adapter so the storage GC handler can purge derivatives without depending
/// on the preview crate.
pub struct PreviewPurger {
    previews: Arc<PreviewService>,
}

impl PreviewPurger {
    pub fn new(previews: Arc<PreviewService>) -> Arc<Self> {
        Arc::new(Self { previews })
    }
}

#[async_trait]
impl DerivativePurger for PreviewPurger {
    async fn purge_blob(&self, blob_hash: &str) {
        if let Err(err) = self.previews.purge_blob(blob_hash).await {
            warn!(blob = %blob_hash, error = %err, "could not purge preview derivatives");
        }
    }
}

pub fn register_preview_jobs(
    registry: &mut JobRegistry,
    previews: Arc<PreviewService>,
    pool: AnyPool,
    router: Arc<StorageRouter>,
) {
    registry.insert(PreviewRenderHandler::new(previews, pool, router));
}
