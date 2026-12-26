//! `crawl_run`, `crawl_seed_expand` and `crawl_robots_refresh` job handlers.
//!
//! All three refuse to run when `[crawl] enabled = false`. That is a terminal
//! `Fail` with a message the admin page repeats, not a retry loop.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;
use tracing::{info, warn};

use localwayback_core::jobs::{JobContext, JobHandler, JobOutcome, JobRegistry};

use crate::error::CrawlError;
use crate::service::CrawlService;

pub const CRAWL_RUN: &str = "crawl_run";
pub const CRAWL_SEED_EXPAND: &str = "crawl_seed_expand";
pub const CRAWL_ROBOTS_REFRESH: &str = "crawl_robots_refresh";

#[derive(Debug, Deserialize)]
struct RunPayload {
    run_id: String,
}

#[derive(Debug, Deserialize)]
struct SeedPayload {
    seed_id: String,
    #[serde(default)]
    run_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RobotsPayload {
    #[serde(default)]
    hosts: Vec<String>,
}

pub struct CrawlRunHandler {
    service: Arc<CrawlService>,
}

impl CrawlRunHandler {
    pub fn new(service: Arc<CrawlService>) -> Arc<Self> {
        Arc::new(Self { service })
    }
}

#[async_trait]
impl JobHandler for CrawlRunHandler {
    fn kind(&self) -> &'static str {
        CRAWL_RUN
    }

    async fn run(&self, ctx: &JobContext, payload: Value) -> JobOutcome {
        if let Err(err) = enabled(&self.service) {
            return JobOutcome::Fail {
                error: err.to_string(),
            };
        }
        let payload: RunPayload = match serde_json::from_value(payload) {
            Ok(payload) => payload,
            Err(err) => {
                return JobOutcome::Fail {
                    error: format!("invalid crawl_run payload: {err}"),
                };
            }
        };
        if ctx.is_cancelled() {
            return JobOutcome::Cancelled;
        }
        let report = match self
            .service
            .process_batch(&payload.run_id, Some(ctx.cancellation_token()))
            .await
        {
            Ok(report) => report,
            Err(err) => {
                warn!(run = %payload.run_id, error = %err, "crawl batch failed");
                if ctx.job.attempts >= ctx.job.max_attempts {
                    self.service
                        .fail_run(&payload.run_id, &err.to_string())
                        .await;
                }
                return JobOutcome::Retry {
                    error: err.to_string(),
                    after: Some(std::time::Duration::from_secs(30)),
                };
            }
        };
        if report.needs_more {
            let delay = std::time::Duration::from_secs(report.retry_after_s.max(1));
            match self
                .service
                .enqueue_next_batch(&payload.run_id, delay)
                .await
            {
                Ok(_) => JobOutcome::Success,
                Err(err) => JobOutcome::Retry {
                    error: format!("could not requeue crawl batch: {err}"),
                    after: Some(std::time::Duration::from_secs(10)),
                },
            }
        } else {
            info!(
                run = %payload.run_id,
                stopped = ?report.stopped,
                pages = report.counters.pages_done,
                "crawl run finished"
            );
            JobOutcome::Success
        }
    }
}

pub struct SeedExpandHandler {
    service: Arc<CrawlService>,
}

impl SeedExpandHandler {
    pub fn new(service: Arc<CrawlService>) -> Arc<Self> {
        Arc::new(Self { service })
    }
}

#[async_trait]
impl JobHandler for SeedExpandHandler {
    fn kind(&self) -> &'static str {
        CRAWL_SEED_EXPAND
    }

    async fn run(&self, ctx: &JobContext, payload: Value) -> JobOutcome {
        if let Err(err) = enabled(&self.service) {
            return JobOutcome::Fail {
                error: err.to_string(),
            };
        }
        let payload: SeedPayload = match serde_json::from_value(payload) {
            Ok(payload) => payload,
            Err(err) => {
                return JobOutcome::Fail {
                    error: format!("invalid crawl_seed_expand payload: {err}"),
                };
            }
        };
        if ctx.is_cancelled() {
            return JobOutcome::Cancelled;
        }
        let Some(run_id) = payload.run_id else {
            return JobOutcome::Fail {
                error: "crawl_seed_expand requires a run_id (start the run through the API/CLI)"
                    .to_string(),
            };
        };
        match self.service.expand_seed(&payload.seed_id, &run_id).await {
            Ok(report) => {
                info!(
                    seed = %payload.seed_id,
                    run = %run_id,
                    enqueued = report.enqueued,
                    "seed expanded"
                );
                if let Err(err) = self
                    .service
                    .enqueue_next_batch(&run_id, std::time::Duration::ZERO)
                    .await
                {
                    return JobOutcome::Retry {
                        error: format!("could not enqueue crawl_run: {err}"),
                        after: Some(std::time::Duration::from_secs(10)),
                    };
                }
                JobOutcome::Success
            }
            Err(err) => {
                // Without this the run stays queued and its site can never be
                // crawled again.
                self.service.fail_run(&run_id, &err.to_string()).await;
                JobOutcome::Fail {
                    error: err.to_string(),
                }
            }
        }
    }
}

pub struct RobotsRefreshHandler {
    service: Arc<CrawlService>,
}

impl RobotsRefreshHandler {
    pub fn new(service: Arc<CrawlService>) -> Arc<Self> {
        Arc::new(Self { service })
    }
}

#[async_trait]
impl JobHandler for RobotsRefreshHandler {
    fn kind(&self) -> &'static str {
        CRAWL_ROBOTS_REFRESH
    }

    async fn run(&self, _ctx: &JobContext, payload: Value) -> JobOutcome {
        if let Err(err) = enabled(&self.service) {
            return JobOutcome::Fail {
                error: err.to_string(),
            };
        }
        let payload: RobotsPayload = serde_json::from_value(payload).unwrap_or_default();
        let mut hosts = payload.hosts;
        if hosts.is_empty() {
            let status = match self.service.status().await {
                Ok(status) => status,
                Err(err) => {
                    return JobOutcome::Retry {
                        error: err.to_string(),
                        after: None,
                    };
                }
            };
            hosts = status.hosts.into_iter().map(|host| host.host).collect();
            // Seed hosts that have never been seen still need a robots file.
            for seed in status.seeds {
                if let Ok((entry, scope)) = CrawlService::seed_parts(&seed)
                    && let Some(host) = CrawlService::seed_host(&seed, &entry, &scope)
                    && !hosts.contains(&host)
                {
                    hosts.push(host);
                }
            }
        }
        let mut failures = 0usize;
        for host in hosts {
            match self.service.refresh_robots(&host).await {
                Ok(_) => {}
                Err(err) => {
                    failures += 1;
                    warn!(host = %host, error = %err, "robots refresh failed");
                }
            }
        }
        if failures > 0 {
            JobOutcome::Retry {
                error: format!("{failures} robots refreshes failed"),
                after: Some(std::time::Duration::from_secs(30 * 60)),
            }
        } else {
            JobOutcome::Success
        }
    }
}

fn enabled(service: &CrawlService) -> crate::Result<()> {
    if !service.crawl_config().enabled {
        return Err(CrawlError::Disabled);
    }
    Ok(())
}

pub fn register_crawl_jobs(registry: &mut JobRegistry, service: Arc<CrawlService>) {
    registry.insert(CrawlRunHandler::new(service.clone()));
    registry.insert(SeedExpandHandler::new(service.clone()));
    registry.insert(RobotsRefreshHandler::new(service));
}
