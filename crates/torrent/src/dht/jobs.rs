//! Durable job handlers for the DHT crawler and metadata fetcher.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use localwayback_core::ids::{new_id, now_ms};
use localwayback_core::jobs::{JobContext, JobHandler, JobOutcome, JobQueue, JobRegistry};
use serde_json::{Value, json};

use crate::dht::repo;
use crate::dht::service::DhtService;
use crate::gate;

pub const DHT_CRAWL: &str = "dht_crawl";
pub const DHT_METADATA_FETCH: &str = "dht_metadata_fetch";
pub const TORRENT_INGEST: &str = "torrent_ingest";

pub struct TorrentIngestGuard {
    service: Arc<DhtService>,
}

impl TorrentIngestGuard {
    pub fn new(service: Arc<DhtService>) -> Arc<Self> {
        Arc::new(Self { service })
    }
}

#[async_trait]
impl JobHandler for TorrentIngestGuard {
    fn kind(&self) -> &'static str {
        TORRENT_INGEST
    }

    async fn run(&self, ctx: &JobContext, _payload: Value) -> JobOutcome {
        let gate_config = config_with_torrents(self.service.config());
        if !gate::effective_torrents(ctx.pool(), &gate_config).await {
            return JobOutcome::Fail {
                error: "torrent support is disabled; set [torrents] enabled = true and acknowledge at /setup/torrents".to_string(),
            };
        }
        JobOutcome::Fail {
            error: "torrent_ingest jobs are not accepted; use POST /api/v1/torrents or `localwayback torrent add`".to_string(),
        }
    }
}

pub struct DhtCrawlHandler {
    service: Arc<DhtService>,
}

impl DhtCrawlHandler {
    pub fn new(service: Arc<DhtService>) -> Arc<Self> {
        Arc::new(Self { service })
    }
}

#[async_trait]
impl JobHandler for DhtCrawlHandler {
    fn kind(&self) -> &'static str {
        DHT_CRAWL
    }

    async fn run(&self, ctx: &JobContext, payload: Value) -> JobOutcome {
        if ctx.is_cancelled() {
            return JobOutcome::Cancelled;
        }
        let config = self.service.config();
        let gate_config = config_with_torrents(config);
        if !gate::effective_torrents(ctx.pool(), &gate_config).await {
            return JobOutcome::Fail {
                error: "torrent support is disabled; set [torrents] enabled = true and acknowledge at /setup/torrents".to_string(),
            };
        }
        if !gate::effective_dht(ctx.pool(), &gate_config).await {
            return JobOutcome::Fail {
                error: "DHT support is disabled; set [torrents] dht_enabled = true and acknowledge at /setup/torrents/dht".to_string(),
            };
        }
        let batch = payload
            .get("batch_size")
            .and_then(Value::as_u64)
            .map(|value| usize::try_from(value).unwrap_or(config.crawl_batch_size))
            .unwrap_or(config.crawl_batch_size)
            .clamp(1, 4096);
        match self
            .service
            .crawl_batch(batch, &ctx.cancellation_token())
            .await
        {
            Ok(report) => {
                ctx.report_progress(&json!({
                    "run_id": report.run_id,
                    "queries": report.queries,
                    "timeouts": report.timeouts,
                    "nodes_stored": report.nodes_stored,
                    "observations": report.observations,
                    "new_discoveries": report.new_discoveries,
                    "budget_remaining": report.budget_remaining,
                }))
                .await;
                if report.stopped {
                    return JobOutcome::Cancelled;
                }
                self.service.requeue_metadata(ctx, batch).await;
                requeue(
                    ctx,
                    DHT_CRAWL,
                    json!({"batch_size": batch}),
                    config.crawl_interval_secs,
                )
                .await;
                JobOutcome::Success
            }
            Err(err) => JobOutcome::Retry {
                error: format!("DHT crawl batch failed: {err}"),
                after: Some(Duration::from_secs(30)),
            },
        }
    }
}

pub struct DhtMetadataHandler {
    service: Arc<DhtService>,
}

impl DhtMetadataHandler {
    pub fn new(service: Arc<DhtService>) -> Arc<Self> {
        Arc::new(Self { service })
    }
}

#[async_trait]
impl JobHandler for DhtMetadataHandler {
    fn kind(&self) -> &'static str {
        DHT_METADATA_FETCH
    }

    async fn run(&self, ctx: &JobContext, payload: Value) -> JobOutcome {
        if ctx.is_cancelled() {
            return JobOutcome::Cancelled;
        }
        let config = self.service.config();
        let gate_config = config_with_torrents(config);
        if !gate::effective_torrents(ctx.pool(), &gate_config).await {
            return JobOutcome::Fail {
                error: "torrent support is disabled; set [torrents] enabled = true and acknowledge at /setup/torrents".to_string(),
            };
        }
        if !gate::effective_dht(ctx.pool(), &gate_config).await {
            return JobOutcome::Fail {
                error: "DHT support is disabled; set [torrents] dht_enabled = true and acknowledge at /setup/torrents/dht".to_string(),
            };
        }
        let limit = payload
            .get("limit")
            .and_then(Value::as_u64)
            .map(|value| usize::try_from(value).unwrap_or(config.crawl_batch_size))
            .unwrap_or(config.crawl_batch_size)
            .clamp(1, 4096);
        match self.service.metadata_batch(limit).await {
            Ok(report) => {
                ctx.report_progress(&json!({
                    "examined": report.examined,
                    "fetched": report.fetched,
                    "filtered": report.filtered,
                    "blocked": report.blocked,
                    "failed": report.failed,
                    "no_peers": report.no_peers,
                }))
                .await;
                if repo::summary(ctx.pool())
                    .await
                    .map(|summary| summary.pending > 0)
                    .unwrap_or(false)
                {
                    requeue(
                        ctx,
                        DHT_METADATA_FETCH,
                        json!({"limit": limit}),
                        config.crawl_interval_secs,
                    )
                    .await;
                }
                JobOutcome::Success
            }
            Err(err) => JobOutcome::Retry {
                error: format!("DHT metadata batch failed: {err}"),
                after: Some(Duration::from_secs(30)),
            },
        }
    }
}

pub fn register_dht_jobs(registry: &mut JobRegistry, service: Arc<DhtService>) {
    registry.insert(DhtCrawlHandler::new(service.clone()));
    registry.insert(DhtMetadataHandler::new(service.clone()));
    registry.insert(TorrentIngestGuard::new(service));
}

async fn requeue(ctx: &JobContext, kind: &str, payload: Value, interval_secs: u64) {
    if ctx.is_cancelled() {
        return;
    }
    if repo::kind_paused(ctx.pool(), kind).await.unwrap_or(false) {
        return;
    }
    if repo::active_jobs(ctx.pool(), kind, Some(&ctx.job.id))
        .await
        .unwrap_or(0)
        > 0
    {
        return;
    }
    let queue = JobQueue::new(
        ctx.pool().clone(),
        format!("dht-{}", new_id()),
        Duration::from_secs(60),
    );
    let run_after = now_ms().saturating_add(
        i64::try_from(interval_secs)
            .unwrap_or(30)
            .saturating_mul(1000),
    );
    if let Err(err) = queue
        .enqueue_with(kind, &payload, 5, run_after, 1_000_000, None)
        .await
    {
        tracing::warn!(kind, error = %err, "could not requeue DHT job");
    }
}

impl DhtService {
    async fn requeue_metadata(&self, ctx: &JobContext, limit: usize) {
        if repo::active_jobs(ctx.pool(), DHT_METADATA_FETCH, Some(&ctx.job.id))
            .await
            .unwrap_or(0)
            > 0
        {
            return;
        }
        requeue(
            ctx,
            DHT_METADATA_FETCH,
            json!({"limit": limit}),
            self.config().crawl_interval_secs,
        )
        .await;
    }
}

// Small adapter: the gate only needs the torrents section.
fn config_with_torrents(
    config: &localwayback_core::config::TorrentsConfig,
) -> localwayback_core::config::Config {
    localwayback_core::config::Config {
        torrents: config.clone(),
        ..localwayback_core::config::Config::default()
    }
}
