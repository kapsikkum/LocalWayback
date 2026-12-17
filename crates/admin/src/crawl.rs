//! Admin queries and commands for `/admin/crawl` and `/api/v1/admin/crawl`.
//!
//! Read paths go straight to [`localwayback_crawl::repo`]; actions build a
//! `CrawlService` from the same handles the rest of the admin console uses.
//! Run-now needs the job queue; dry-run only needs a fetcher and never touches
//! the storage tiers.

use std::sync::Arc;

use localwayback_crawl::model::{CrawlRun, HostState, Seed};
use localwayback_crawl::{CrawlService, DryRunReport, NewSeed, repo};
use serde::Serialize;

use crate::error::{AdminError, Result};
use crate::state::AdminState;

#[derive(Debug, Clone, Serialize)]
pub struct CrawlOverview {
    pub enabled: bool,
    pub seeds: Vec<Seed>,
    pub runs: Vec<CrawlRun>,
    pub hosts: Vec<HostState>,
    pub active_runs: usize,
    pub paused_hosts: usize,
    pub blocklisted_hosts: usize,
}

pub async fn overview(state: &AdminState) -> Result<CrawlOverview> {
    let seeds = repo::list_seeds(&state.pool).await?;
    let runs = repo::list_runs(&state.pool, 100).await?;
    let hosts = repo::list_hosts(&state.pool, 500).await?;
    let now = localwayback_core::ids::now_ms();
    Ok(CrawlOverview {
        enabled: state
            .config
            .as_ref()
            .map(|config| config.crawl.enabled)
            .unwrap_or(false),
        active_runs: runs
            .iter()
            .filter(|run| {
                matches!(
                    run.status,
                    localwayback_crawl::RunStatus::Running | localwayback_crawl::RunStatus::Queued
                )
            })
            .count(),
        paused_hosts: hosts
            .iter()
            .filter(|host| host.circuit_open_until.is_some_and(|until| until > now))
            .count(),
        blocklisted_hosts: hosts.iter().filter(|host| host.blocklisted).count(),
        seeds,
        runs,
        hosts,
    })
}

fn service(state: &AdminState) -> Result<Arc<CrawlService>> {
    let config = state.config()?.clone();
    let data_dir = state.data_dir()?.to_path_buf();
    let service = CrawlService::new(
        state.pool.clone(),
        config,
        None,
        data_dir,
        None,
        state.jobs.clone(),
    )?;
    Ok(service)
}

pub async fn add_seed(state: &AdminState, new: NewSeed) -> Result<String> {
    let service = service(state)?;
    service.add_seed(new).await.map_err(map_error)
}

pub async fn run_seed(state: &AdminState, seed_id: &str) -> Result<String> {
    let service = service(state)?;
    Ok(service.start_run(seed_id).await?)
}

pub async fn dry_run(state: &AdminState, seed_id: &str) -> Result<DryRunReport> {
    let service = service(state)?;
    Ok(service.dry_run(seed_id).await?)
}

pub async fn pause_seed(state: &AdminState, seed_id: &str, paused: bool) -> Result<()> {
    let service = service(state)?;
    service.set_seed_paused(seed_id, paused).await?;
    Ok(())
}

pub async fn set_seed_enabled(state: &AdminState, seed_id: &str, enabled: bool) -> Result<()> {
    let service = service(state)?;
    service.set_seed_enabled(seed_id, enabled).await?;
    Ok(())
}

pub async fn pause_run(state: &AdminState, run_id: &str, paused: bool) -> Result<bool> {
    let service = service(state)?;
    if paused {
        Ok(service.pause_run(run_id).await?)
    } else {
        Ok(service.resume_run(run_id).await?)
    }
}

pub async fn cancel_run(state: &AdminState, run_id: &str) -> Result<bool> {
    let service = service(state)?;
    Ok(service.cancel_run(run_id).await?)
}

pub async fn set_host_blocklisted(state: &AdminState, host: &str, blocked: bool) -> Result<()> {
    repo::set_host_blocklisted(&state.pool, host, blocked).await?;
    Ok(())
}

/// Convert a crawl error into an admin conflict where that is the honest
/// mapping (disabled crawler, paused seed).
pub fn map_error(err: localwayback_crawl::CrawlError) -> AdminError {
    match err {
        localwayback_crawl::CrawlError::Disabled => AdminError::Conflict(err.to_string()),
        localwayback_crawl::CrawlError::SeedNotFound(_)
        | localwayback_crawl::CrawlError::RunNotFound(_) => AdminError::NotFound(err.to_string()),
        other => AdminError::Invalid(other.to_string()),
    }
}
