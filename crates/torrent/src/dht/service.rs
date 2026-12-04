//! DHT crawl batches and BEP 9 metadata batches.
//!
//! The crawl job touches only DHT index tables. It never downloads payloads;
//! metadata is validated through the same torrent validator as an upload.

use std::sync::Arc;
use std::time::Duration;

use localwayback_core::config::TorrentsConfig;
use localwayback_core::ids::now_ms;
use serde::Serialize;
use serde_json::json;
use sqlx::SqlitePool;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::bencode::Value;
use crate::dht::{codec, filter, metadata, repo};
use crate::error::{Result, TorrentError};
use crate::model::SourceSpec;
use crate::parse::parse_torrent;
use crate::service::TorrentService;

#[derive(Debug, Clone, Default, Serialize)]
pub struct CrawlReport {
    pub run_id: String,
    pub queries: u64,
    pub timeouts: u64,
    pub nodes_seen: u64,
    pub nodes_stored: u64,
    pub observations: u64,
    pub new_discoveries: i64,
    pub budget_remaining: i64,
    pub stopped: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct MetadataReport {
    pub examined: u64,
    pub fetched: u64,
    pub filtered: u64,
    pub blocked: u64,
    pub failed: u64,
    pub no_peers: u64,
    pub torrents_created: u64,
}

pub struct DhtService {
    pool: SqlitePool,
    torrents: Arc<TorrentService>,
    config: TorrentsConfig,
}

impl DhtService {
    pub fn new(pool: SqlitePool, torrents: Arc<TorrentService>, config: TorrentsConfig) -> Self {
        Self {
            pool,
            torrents,
            config,
        }
    }

    pub fn config(&self) -> &TorrentsConfig {
        &self.config
    }

    pub async fn crawl_batch(
        &self,
        batch_size: usize,
        cancel: &CancellationToken,
    ) -> Result<CrawlReport> {
        if !self.config.dht_enabled {
            return Err(TorrentError::Invalid(
                "DHT crawling is disabled in this configuration".to_string(),
            ));
        }
        let node_id = repo::ensure_node_id(&self.pool).await?;
        let node =
            crate::dht::node::DhtNode::bind(&self.config, self.pool.clone(), &node_id).await?;
        let our_id = codec::id_from_hex(&node_id)
            .ok_or_else(|| TorrentError::Internal("invalid dht node id".to_string()))?;
        let started = now_ms();
        let mut counters = json!({"queries": 0, "timeouts": 0, "nodes_seen": 0, "nodes_stored": 0, "observations": 0});
        let run_id = repo::start_run(&self.pool, &counters).await?;
        let mut report = CrawlReport {
            run_id: run_id.clone(),
            ..CrawlReport::default()
        };

        let mut budget = self.hourly_remaining().await.unwrap_or(0);
        report.budget_remaining = budget;

        for bootstrap in &self.config.bootstrap {
            if cancel.is_cancelled() {
                report.stopped = true;
                break;
            }
            let Some(addr) = resolve_addr(bootstrap).await else {
                warn!(bootstrap = %bootstrap, "could not resolve DHT bootstrap node");
                continue;
            };
            let target = codec::random_id();
            match node.find_node(&addr, &target).await {
                Ok(response) => {
                    report.queries += 1;
                    self.harvest_response(&response, &addr, &our_id, "", now_ms(), &mut report)
                        .await;
                }
                Err(err) => {
                    report.timeouts += 1;
                    warn!(bootstrap = %addr, error = %err, "DHT bootstrap query failed");
                }
            }
        }

        let stale_before = now_ms().saturating_sub(
            i64::try_from(self.config.node_refresh_secs)
                .unwrap_or(900)
                .saturating_mul(1000),
        );
        let mut candidates = repo::refresh_candidates(&self.pool, stale_before, batch_size as i64)
            .await
            .unwrap_or_default();
        if candidates.is_empty() {
            candidates = repo::random_nodes(&self.pool, batch_size as i64)
                .await
                .unwrap_or_default();
        }
        let local_addr = node.local_addr().map(|addr| addr.to_string());
        for candidate in candidates.into_iter().take(batch_size) {
            if cancel.is_cancelled() {
                report.stopped = true;
                break;
            }
            if local_addr.as_deref() == Some(candidate.addr.as_str()) {
                continue;
            }
            if budget > 0 {
                budget -= 1;
                let hash = codec::random_id_hex();
                match node.get_peers(&candidate.addr, &hash).await {
                    Ok(response) => {
                        report.queries += 1;
                        self.harvest_response(
                            &response,
                            &candidate.addr,
                            &our_id,
                            &hash,
                            now_ms(),
                            &mut report,
                        )
                        .await;
                    }
                    Err(_) => {
                        report.timeouts += 1;
                        let _ = repo::mark_node_failure(&self.pool, &candidate.id, now_ms()).await;
                    }
                }
            } else {
                let target = codec::random_id();
                match node.find_node(&candidate.addr, &target).await {
                    Ok(response) => {
                        report.queries += 1;
                        self.harvest_response(
                            &response,
                            &candidate.addr,
                            &our_id,
                            "",
                            now_ms(),
                            &mut report,
                        )
                        .await;
                    }
                    Err(_) => {
                        report.timeouts += 1;
                        let _ = repo::mark_node_failure(&self.pool, &candidate.id, now_ms()).await;
                    }
                }
            }
        }

        repo::rollup_discoveries(&self.pool).await?;
        let retention = i64::try_from(self.config.observation_retention_days)
            .unwrap_or(30)
            .saturating_mul(86_400_000);
        let _ = repo::prune_observations(&self.pool, now_ms().saturating_sub(retention)).await;
        report.new_discoveries = repo::new_discoveries_since(&self.pool, started)
            .await
            .unwrap_or(0);
        report.budget_remaining = self.hourly_remaining().await.unwrap_or(0);

        counters = json!({
            "queries": report.queries,
            "timeouts": report.timeouts,
            "nodes_seen": report.nodes_seen,
            "nodes_stored": report.nodes_stored,
            "observations": report.observations,
            "new_discoveries": report.new_discoveries,
            "budget_remaining": report.budget_remaining,
        });
        repo::finish_run(
            &self.pool,
            &run_id,
            &counters,
            if report.stopped {
                Some("cancelled")
            } else {
                None
            },
        )
        .await?;
        node.shutdown();
        Ok(report)
    }

    pub async fn metadata_batch(&self, limit: usize) -> Result<MetadataReport> {
        let mut report = MetadataReport::default();
        let discoveries =
            repo::discoveries_due(&self.pool, limit as i64, self.config.metadata_attempts).await?;
        for discovery in discoveries {
            report.examined += 1;
            if repo::blocklist_contains(&self.pool, &discovery.info_hash).await? {
                repo::set_discovery_state(
                    &self.pool,
                    &discovery.info_hash,
                    "blocked",
                    Some("blocklist"),
                )
                .await?;
                report.blocked += 1;
                continue;
            }
            let Some(hash) = codec::id_from_hex(&discovery.info_hash) else {
                repo::set_discovery_state(
                    &self.pool,
                    &discovery.info_hash,
                    "skipped",
                    Some("invalid infohash"),
                )
                .await?;
                report.filtered += 1;
                continue;
            };
            let peers = repo::peers_for_discovery(
                &self.pool,
                &discovery.info_hash,
                self.config.metadata_peer_attempts as i64,
            )
            .await?;
            if peers.is_empty() {
                repo::record_attempt_failure(
                    &self.pool,
                    &discovery.info_hash,
                    "no observed peers",
                    self.config.metadata_attempts,
                )
                .await?;
                report.no_peers += 1;
                continue;
            }

            let mut success = false;
            let mut last_error = String::new();
            for peer in peers {
                match metadata::fetch_info(
                    &peer,
                    &hash,
                    Duration::from_millis(self.config.query_timeout_ms),
                )
                .await
                {
                    Ok(info) => match self.store_info(&discovery.info_hash, info).await {
                        Ok(StoreOutcome::Stored) => {
                            success = true;
                            report.fetched += 1;
                            report.torrents_created += 1;
                            repo::set_discovery_state(
                                &self.pool,
                                &discovery.info_hash,
                                "fetched",
                                None,
                            )
                            .await?;
                            break;
                        }
                        Ok(StoreOutcome::Duplicate) => {
                            success = true;
                            report.fetched += 1;
                            repo::set_discovery_state(
                                &self.pool,
                                &discovery.info_hash,
                                "fetched",
                                None,
                            )
                            .await?;
                            break;
                        }
                        Ok(StoreOutcome::Skipped(reason)) => {
                            success = true;
                            report.filtered += 1;
                            repo::set_discovery_state(
                                &self.pool,
                                &discovery.info_hash,
                                "skipped",
                                Some(&reason),
                            )
                            .await?;
                            break;
                        }
                        Err(err) => last_error = err.to_string(),
                    },
                    Err(err) => last_error = err.to_string(),
                }
            }
            if !success {
                let state = repo::record_attempt_failure(
                    &self.pool,
                    &discovery.info_hash,
                    &last_error,
                    self.config.metadata_attempts,
                )
                .await?;
                if state == "failed" {
                    report.failed += 1;
                }
            }
        }
        Ok(report)
    }

    async fn store_info(&self, expected_hash: &str, info: Vec<u8>) -> Result<StoreOutcome> {
        let mut wrapper = Vec::with_capacity(info.len() + 8);
        wrapper.extend_from_slice(b"d4:info");
        wrapper.extend_from_slice(&info);
        wrapper.push(b'e');
        let parsed = parse_torrent(&wrapper)?;
        if parsed.info_hash != expected_hash {
            return Err(TorrentError::Invalid(format!(
                "BEP 9 metadata hashed to {}, expected {expected_hash}",
                parsed.info_hash
            )));
        }
        match filter::evaluate(&self.config, &parsed) {
            filter::FilterDecision::Skip(reason) => Ok(StoreOutcome::Skipped(reason)),
            filter::FilterDecision::Accept => {
                let result = self
                    .torrents
                    .add_bytes(
                        wrapper,
                        &format!("{expected_hash}.torrent"),
                        SourceSpec::dht(expected_hash),
                        "dht",
                    )
                    .await?;
                if result.deduplicated {
                    Ok(StoreOutcome::Duplicate)
                } else {
                    Ok(StoreOutcome::Stored)
                }
            }
        }
    }

    async fn harvest_response(
        &self,
        response: &Value,
        responder: &str,
        our_id: &[u8; 20],
        info_hash: &str,
        now: i64,
        report: &mut CrawlReport,
    ) {
        let Some(r) = response.get("r") else {
            return;
        };
        if let Some(id) = codec::get_bytes(r, "id").and_then(|id| <[u8; 20]>::try_from(id).ok()) {
            let hex_id = hex::encode(id);
            report.nodes_seen += 1;
            if repo::store_node(
                &self.pool,
                &hex_id,
                responder,
                codec::bucket_index(our_id, &id),
                self.config.node_bucket_size,
                now,
            )
            .await
            .is_ok()
            {
                report.nodes_stored += 1;
            }
        }
        if let Some(nodes) = codec::get_bytes(r, "nodes") {
            for (id, addr) in codec::parse_compact_nodes(nodes) {
                report.nodes_seen += 1;
                if let Some(id_bytes) = codec::id_from_hex(&id)
                    && repo::store_node(
                        &self.pool,
                        &id,
                        &addr,
                        codec::bucket_index(our_id, &id_bytes),
                        self.config.node_bucket_size,
                        now,
                    )
                    .await
                    .is_ok()
                {
                    report.nodes_stored += 1;
                }
            }
        }
        if !info_hash.is_empty()
            && let Some(values) = r.get("values")
        {
            for peer in codec::parse_compact_peers(values) {
                if repo::record_observation(&self.pool, info_hash, "", &peer, "get_peers", now)
                    .await
                    .unwrap_or(false)
                {
                    report.observations += 1;
                }
            }
        }
    }

    async fn hourly_remaining(&self) -> Result<i64> {
        let since = now_ms().saturating_sub(3_600_000);
        let used = repo::new_discoveries_since(&self.pool, since).await?;
        Ok(i64::try_from(self.config.max_infohashes_per_hour)
            .unwrap_or(i64::MAX)
            .saturating_sub(used)
            .max(0))
    }
}

enum StoreOutcome {
    Stored,
    Duplicate,
    Skipped(String),
}

async fn resolve_addr(value: &str) -> Option<String> {
    if let Ok(addr) = value.parse::<std::net::SocketAddr>() {
        return Some(addr.to_string());
    }
    tokio::net::lookup_host(value)
        .await
        .ok()?
        .next()
        .map(|addr| addr.to_string())
}
