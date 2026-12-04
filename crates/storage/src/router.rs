//! Placement routing, read failover, replication and watermark eviction.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use localwayback_core::config::{PlacementConfig, StorageConfig, TierConfig};
use localwayback_core::domain::{PlacementMode, ReplicaState};
use localwayback_core::ids::now_ms;
use localwayback_core::jobs::JobEnqueuer;
use localwayback_core::repos::{audit, blobs, replicas, tiers, trash};
use parking_lot::RwLock;
use sqlx::SqlitePool;
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::io::StreamReader;
use tracing::{debug, info, warn};

use crate::backend::{BlobReader, ByteRange, PutReceipt, StorageBackend};
use crate::error::{Result, StorageError};
use crate::factory::BackendFactory;
use crate::integrity::{self, DualHasher};
use crate::key::{blob_key, staging_key};

const STREAM_CHUNK: usize = 64 * 1024;
const READ_CHANNEL_DEPTH: usize = 4;
const WRITE_CHANNEL_DEPTH: usize = 4;
const TIER_UNHEALTHY_AFTER: u32 = 3;
const HEALTH_TTL_MS: i64 = 10_000;
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// One configured tier plus its live backend.
pub struct TierRuntime {
    pub config: TierConfig,
    pub backend: Arc<dyn StorageBackend>,
}

#[derive(Debug, Clone, Default)]
struct HealthSnapshot {
    healthy: bool,
    consecutive_failures: u32,
    last_checked_ms: i64,
    last_error: Option<String>,
}

impl HealthSnapshot {
    fn healthy_now() -> Self {
        Self {
            healthy: true,
            ..Self::default()
        }
    }
}

/// Result of placing a blob.
#[derive(Debug, Clone)]
pub struct PlacementReceipt {
    pub blob_hash: String,
    pub sha256_hex: String,
    pub size_bytes: u64,
    /// Tiers that received the blob synchronously.
    pub replicas: Vec<String>,
    /// Tiers queued for asynchronous replication.
    pub enqueued: Vec<String>,
}

/// Blob-level metadata that is persisted with a placement.
#[derive(Debug, Clone)]
pub struct BlobMeta {
    pub mime: Option<String>,
    pub media_kind: String,
    pub format_id: Option<String>,
}

impl Default for BlobMeta {
    fn default() -> Self {
        Self {
            mime: None,
            media_kind: "other".to_string(),
            format_id: None,
        }
    }
}

/// One finalized replica produced by [`StorageRouter::place`].
#[derive(Debug, Clone)]
pub struct PlacedReplica {
    pub tier: String,
    pub backend_key: String,
    pub bytes: u64,
}

/// Result of writing bytes to storage but before any database commit.
#[derive(Debug, Clone)]
pub struct PlacementOutcome {
    pub blob_hash: String,
    pub sha256_hex: String,
    pub size_bytes: u64,
    pub replicas: Vec<PlacedReplica>,
    /// Tiers to replicate to asynchronously after the caller commits.
    pub async_targets: Vec<String>,
    /// Optional fanout targets that lost the race but are non-fatal.
    pub failed_optional_targets: Vec<String>,
    /// Set when some tier committed but finalisation failed for another.
    pub partial_error: Option<String>,
}

/// Trash purge result.
#[derive(Debug, Clone, Default)]
pub struct PurgeReport {
    pub examined: u64,
    pub purged: u64,
    pub failed: u64,
}

#[derive(Debug, Clone)]
pub struct EvictionReport {
    pub tier: String,
    pub used_before: i64,
    pub used_after: i64,
    pub high_watermark_bytes: i64,
    pub low_watermark_bytes: i64,
    pub evicted: u64,
    pub freed_bytes: i64,
    pub skipped: u64,
}

#[derive(Debug, Clone)]
pub struct TierProbeReport {
    pub tier: String,
    pub healthy: bool,
    pub error: Option<String>,
    pub used_bytes: Option<u64>,
    pub latency_ms: u64,
}

#[derive(Debug, Clone)]
pub struct TierHealthView {
    pub tier: String,
    pub healthy: bool,
    pub writable: bool,
    pub readable: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ReadinessReport {
    pub ready: bool,
    pub db_ok: bool,
    pub tiers: Vec<TierHealthView>,
}

/// Routes reads and writes across tiers and keeps replica bookkeeping.
pub struct StorageRouter {
    tiers: BTreeMap<String, Arc<TierRuntime>>,
    placement: PlacementConfig,
    pool: SqlitePool,
    enqueuer: Option<Arc<dyn JobEnqueuer>>,
    health: Arc<RwLock<HashMap<String, HealthSnapshot>>>,
    trash_retention_days: u32,
}

impl StorageRouter {
    /// Build all backends and register tiers in the database.
    pub async fn new(
        storage: &StorageConfig,
        pool: SqlitePool,
        enqueuer: Option<Arc<dyn JobEnqueuer>>,
    ) -> Result<Self> {
        let mut built = Vec::with_capacity(storage.tiers.len());
        for tier in &storage.tiers {
            built.push((tier.name.clone(), BackendFactory::build(tier)?));
        }
        Self::with_backends(storage, pool, enqueuer, built).await
    }

    /// Construct a router over caller-supplied backends. Backend construction
    /// lives in [`BackendFactory`]; this hook exists so tests can inject fault
    /// wrappers without changing configuration.
    #[doc(hidden)]
    pub async fn with_backends(
        storage: &StorageConfig,
        pool: SqlitePool,
        enqueuer: Option<Arc<dyn JobEnqueuer>>,
        backends: Vec<(String, Arc<dyn StorageBackend>)>,
    ) -> Result<Self> {
        let mut tiers_map = BTreeMap::new();
        let now = now_ms();
        for (name, backend) in backends {
            let tier = storage
                .tier(&name)
                .ok_or_else(|| StorageError::UnknownTier(name.clone()))?;
            tiers::upsert(&pool, tier, now).await?;
            tiers_map.insert(
                name,
                Arc::new(TierRuntime {
                    config: tier.clone(),
                    backend,
                }),
            );
        }
        if tiers_map.len() != storage.tiers.len() {
            return Err(StorageError::Config(format!(
                "router needs a backend for every configured tier ({} configured, {} supplied)",
                storage.tiers.len(),
                tiers_map.len()
            )));
        }

        let health = tiers_map
            .keys()
            .map(|name| (name.clone(), HealthSnapshot::healthy_now()))
            .collect();

        Ok(Self {
            tiers: tiers_map,
            placement: storage.placement.clone(),
            pool,
            enqueuer,
            health: Arc::new(RwLock::new(health)),
            trash_retention_days: storage.trash_retention_days,
        })
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub fn placement(&self) -> &PlacementConfig {
        &self.placement
    }

    pub fn tier(&self, name: &str) -> Result<Arc<TierRuntime>> {
        self.tiers
            .get(name)
            .cloned()
            .ok_or_else(|| StorageError::UnknownTier(name.to_string()))
    }

    pub fn tiers(&self) -> impl Iterator<Item = &Arc<TierRuntime>> {
        self.tiers.values()
    }

    pub fn tier_names(&self) -> Vec<String> {
        self.tiers.keys().cloned().collect()
    }

    pub fn enqueuer(&self) -> Option<&Arc<dyn JobEnqueuer>> {
        self.enqueuer.as_ref()
    }

    // ---------------------------------------------------------------- writes

    /// Stream a blob into the tiers selected by `placement_key` and persist it.
    pub async fn put(
        &self,
        reader: BlobReader,
        placement_key: &str,
        size_hint: Option<u64>,
        expected_blake3: Option<&str>,
    ) -> Result<PlacementReceipt> {
        let outcome = self
            .place(reader, placement_key, size_hint, expected_blake3)
            .await?;
        let receipt = self.persist(&outcome, &BlobMeta::default()).await?;
        if let Some(err) = &outcome.partial_error {
            return Err(StorageError::Backend {
                backend: "router".to_string(),
                message: format!(
                    "blob {} committed to {} tier(s), but finalising failed for {err}",
                    outcome.blob_hash,
                    outcome.replicas.len()
                ),
            });
        }
        Ok(receipt)
    }

    /// Place bytes on disk without touching the database. Used by ingest so
    /// blob, replicas and item can commit in one transaction.
    pub async fn place(
        &self,
        reader: BlobReader,
        placement_key: &str,
        size_hint: Option<u64>,
        expected_blake3: Option<&str>,
    ) -> Result<PlacementOutcome> {
        let rule = self.placement.rule_for(placement_key).clone();

        let (sync_names, async_names) = match rule.mode {
            PlacementMode::HotThenReplicate | PlacementMode::DirectToTier => {
                (rule.write.clone(), rule.replicate.clone())
            }
            PlacementMode::SimultaneousFanout => {
                let mut all = rule.write.clone();
                all.extend(rule.replicate.iter().cloned());
                (all, Vec::new())
            }
        };

        if sync_names.is_empty() {
            return Err(StorageError::Config(format!(
                "placement rule {placement_key:?} has no write tiers"
            )));
        }

        let mut targets = Vec::new();
        for name in &sync_names {
            let runtime = self.tier(name)?;
            if !runtime.config.writable {
                return Err(StorageError::Capability {
                    tier: name.clone(),
                    capability: "writable",
                });
            }
            targets.push((name.clone(), runtime.backend.clone()));
        }

        let required = match rule.mode {
            PlacementMode::SimultaneousFanout => rule
                .quorum
                .unwrap_or(sync_names.len())
                .clamp(1, sync_names.len()),
            _ => sync_names.len(),
        };

        let staging = staging_key();
        let results = self.tee_write(&targets, &staging, reader, size_hint).await;

        let mut successes: Vec<(String, PutReceipt)> = Vec::new();
        let mut failed_targets: Vec<(String, String)> = Vec::new();
        for (name, result) in results {
            match result {
                Ok(receipt) => successes.push((name, receipt)),
                Err(err) => failed_targets.push((name, err.to_string())),
            }
        }

        if successes.len() < required {
            self.cleanup_staging(&targets, &staging).await;
            let detail = failed_targets
                .iter()
                .map(|(name, err)| format!("{name}: {err}"))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(StorageError::Backend {
                backend: "router".to_string(),
                message: format!(
                    "only {} of {required} required tiers accepted the write ({detail})",
                    successes.len()
                ),
            });
        }

        let reference_blake3 = successes[0].1.blake3.clone();
        let reference_sha256 = successes[0].1.sha256.clone();
        let reference_bytes = successes[0].1.bytes;
        for (name, receipt) in &successes {
            if receipt.blake3 != reference_blake3
                || receipt.sha256 != reference_sha256
                || receipt.bytes != reference_bytes
            {
                self.cleanup_staging(&targets, &staging).await;
                return Err(StorageError::Backend {
                    backend: "router".to_string(),
                    message: format!(
                        "tier {name} produced different digests than {}: {} vs {}",
                        successes[0].0, receipt.blake3, reference_blake3
                    ),
                });
            }
        }

        if let Some(expected) = expected_blake3
            && reference_blake3 != expected
        {
            self.cleanup_staging(&targets, &staging).await;
            return Err(StorageError::DigestMismatch {
                key: staging,
                expected: expected.to_string(),
                actual: reference_blake3.clone(),
            });
        }

        let final_key = blob_key(&reference_blake3)?;
        let mut finalized: Vec<(String, u64)> = Vec::new();
        let mut finalize_error: Option<String> = None;

        for (name, receipt) in successes {
            let backend = self.tier(&name)?.backend.clone();
            match backend.move_object(&staging, &final_key).await {
                Ok(()) => finalized.push((name, receipt.bytes)),
                Err(err) => {
                    warn!(tier = %name, error = %err, "could not finalise staged object");
                    let _ = backend.delete(&staging).await;
                    finalize_error = Some(format!("{name}: {err}"));
                }
            }
        }

        if finalized.is_empty() {
            return Err(StorageError::Backend {
                backend: "router".to_string(),
                message: format!(
                    "no tier could finalise the object: {}",
                    finalize_error.unwrap_or_default()
                ),
            });
        }

        let replicas: Vec<PlacedReplica> = finalized
            .into_iter()
            .map(|(tier, bytes)| PlacedReplica {
                tier,
                backend_key: final_key.clone(),
                bytes,
            })
            .collect();

        let failed_optional_targets = failed_targets
            .into_iter()
            .map(|(name, _)| name)
            .filter(|name| sync_names.contains(name))
            .collect();

        Ok(PlacementOutcome {
            blob_hash: reference_blake3,
            sha256_hex: reference_sha256,
            size_bytes: reference_bytes,
            replicas,
            async_targets: async_names,
            failed_optional_targets,
            partial_error: finalize_error,
        })
    }

    /// Persist a placement outcome (blob + replicas) and enqueue replication.
    pub async fn persist(
        &self,
        outcome: &PlacementOutcome,
        meta: &BlobMeta,
    ) -> Result<PlacementReceipt> {
        let now = now_ms();
        blobs::upsert(
            &self.pool,
            &blobs::NewBlob {
                blake3_hex: outcome.blob_hash.clone(),
                sha256_hex: outcome.sha256_hex.clone(),
                size_bytes: outcome.size_bytes,
                mime: meta.mime.clone(),
                media_kind: meta.media_kind.clone(),
                format_id: meta.format_id.clone(),
            },
            now,
        )
        .await?;

        for replica in &outcome.replicas {
            replicas::upsert_present(
                &self.pool,
                &outcome.blob_hash,
                &replica.tier,
                &replica.backend_key,
                replica.bytes,
                now,
            )
            .await?;
        }

        let enqueued = self.enqueue_placement(outcome).await;
        Ok(PlacementReceipt {
            blob_hash: outcome.blob_hash.clone(),
            sha256_hex: outcome.sha256_hex.clone(),
            size_bytes: outcome.size_bytes,
            replicas: outcome
                .replicas
                .iter()
                .map(|replica| replica.tier.clone())
                .collect(),
            enqueued,
        })
    }

    /// Enqueue replication for async/failed targets. Safe to call after the
    /// caller's own transaction commits.
    pub async fn enqueue_placement(&self, outcome: &PlacementOutcome) -> Vec<String> {
        let source_tier = match outcome.replicas.first() {
            Some(replica) => replica.tier.clone(),
            None => return Vec::new(),
        };
        let mut targets = outcome.async_targets.clone();
        targets.extend(outcome.failed_optional_targets.iter().cloned());
        targets.sort();
        targets.dedup();

        let mut enqueued = Vec::new();
        for target in targets {
            if outcome
                .replicas
                .iter()
                .any(|replica| replica.tier == target)
            {
                continue;
            }
            if self
                .enqueue_replication(&outcome.blob_hash, &target, &source_tier)
                .await
                .is_some()
            {
                enqueued.push(target);
            }
        }
        enqueued
    }

    /// Write one stream to several backends concurrently using bounded tee
    /// channels. Every backend computes its own digests; the caller verifies
    /// they agree.
    async fn tee_write(
        &self,
        targets: &[(String, Arc<dyn StorageBackend>)],
        staging: &str,
        mut reader: BlobReader,
        size_hint: Option<u64>,
    ) -> Vec<(String, Result<PutReceipt>)> {
        if targets.is_empty() {
            return Vec::new();
        }
        if targets.len() == 1 {
            let (name, backend) = &targets[0];
            let result = backend.put_stream(staging, reader, size_hint).await;
            return vec![(name.clone(), result)];
        }

        let mut senders = Vec::with_capacity(targets.len());
        let mut tasks = Vec::with_capacity(targets.len());
        for (name, backend) in targets {
            let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(WRITE_CHANNEL_DEPTH);
            senders.push(tx);
            let stream = ReceiverStream::new(rx);
            let stream_reader: BlobReader = Box::pin(StreamReader::new(stream));
            let backend = backend.clone();
            let name = name.clone();
            let key = staging.to_string();
            tasks.push(tokio::spawn(async move {
                let result = backend.put_stream(&key, stream_reader, size_hint).await;
                (name, result)
            }));
        }

        let mut buffer = vec![0u8; STREAM_CHUNK];
        let mut source_error: Option<String> = None;
        loop {
            match reader.read(&mut buffer).await {
                Ok(0) => break,
                Ok(n) => {
                    let chunk = Bytes::copy_from_slice(&buffer[..n]);
                    for sender in &senders {
                        let _ = sender.send(Ok(chunk.clone())).await;
                    }
                }
                Err(err) => {
                    source_error = Some(err.to_string());
                    for sender in &senders {
                        let _ = sender.send(Err(io::Error::other(err.to_string()))).await;
                    }
                    break;
                }
            }
        }
        drop(senders);

        let mut results = Vec::with_capacity(tasks.len());
        for task in tasks {
            match task.await {
                Ok(pair) => results.push(pair),
                Err(err) => results.push((
                    "unknown".to_string(),
                    Err(StorageError::Join(err.to_string())),
                )),
            }
        }

        if let Some(err) = source_error {
            return results
                .into_iter()
                .map(|(name, _)| {
                    (
                        name,
                        Err(StorageError::Backend {
                            backend: "source".to_string(),
                            message: format!("input stream failed: {err}"),
                        }),
                    )
                })
                .collect();
        }
        results
    }

    async fn cleanup_staging(&self, targets: &[(String, Arc<dyn StorageBackend>)], staging: &str) {
        for (_, backend) in targets {
            let _ = backend.delete(staging).await;
        }
    }

    /// Copy a blob into another tier with copy → verify → commit ordering.
    pub async fn replicate_to_tier(
        &self,
        blob_hash: &str,
        target_tier: &str,
        reader: BlobReader,
        size_hint: Option<u64>,
    ) -> Result<String> {
        let blob = blobs::get(&self.pool, blob_hash)
            .await?
            .ok_or_else(|| StorageError::NotFound(blob_hash.to_string()))?;
        let runtime = self.tier(target_tier)?;
        if !runtime.config.writable {
            return Err(StorageError::Capability {
                tier: target_tier.to_string(),
                capability: "writable",
            });
        }

        if let Some(existing) = replicas::get(&self.pool, blob_hash, target_tier).await?
            && existing.state == ReplicaState::Present.as_str()
        {
            return Ok(existing.backend_key);
        }

        let staging = staging_key();
        let receipt = runtime
            .backend
            .put_stream(&staging, reader, size_hint)
            .await?;

        let expected_size = u64::try_from(blob.size_bytes).unwrap_or(0);
        if receipt.blake3 != blob_hash {
            let _ = runtime.backend.delete(&staging).await;
            return Err(StorageError::DigestMismatch {
                key: staging,
                expected: blob_hash.to_string(),
                actual: receipt.blake3,
            });
        }
        if receipt.sha256 != blob.sha256_hex || receipt.bytes != expected_size {
            let _ = runtime.backend.delete(&staging).await;
            return Err(StorageError::SizeMismatch {
                key: staging,
                expected: expected_size,
                actual: receipt.bytes,
            });
        }

        let final_key = blob_key(blob_hash)?;
        runtime.backend.move_object(&staging, &final_key).await?;
        replicas::upsert_present(
            &self.pool,
            blob_hash,
            target_tier,
            &final_key,
            receipt.bytes,
            now_ms(),
        )
        .await?;
        Ok(final_key)
    }

    /// Delete one replica (used by eviction and after migration commits).
    pub async fn delete_replica(&self, blob_hash: &str, tier: &str) -> Result<()> {
        let Some(replica) = replicas::get(&self.pool, blob_hash, tier).await? else {
            return Ok(());
        };
        let runtime = self.tier(tier)?;
        replicas::set_state(
            &self.pool,
            blob_hash,
            tier,
            ReplicaState::Evicting,
            None,
            now_ms(),
        )
        .await?;

        if let Err(err) = runtime.backend.delete(&replica.backend_key).await {
            replicas::set_state(
                &self.pool,
                blob_hash,
                tier,
                ReplicaState::Corrupt,
                Some(&err.to_string()),
                now_ms(),
            )
            .await?;
            return Err(err);
        }

        replicas::set_state(
            &self.pool,
            blob_hash,
            tier,
            ReplicaState::Missing,
            None,
            now_ms(),
        )
        .await?;
        audit::append(
            &self.pool,
            "system",
            "replica.delete",
            Some("blob"),
            Some(blob_hash),
            Some(&format!("{{\"tier\":\"{tier}\"}}")),
            None,
        )
        .await?;
        Ok(())
    }

    async fn enqueue_replication(
        &self,
        blob_hash: &str,
        target_tier: &str,
        source_tier: &str,
    ) -> Option<String> {
        let enqueuer = self.enqueuer.as_ref()?;
        let payload = serde_json::json!({
            "blob_hash": blob_hash,
            "target_tier": target_tier,
            "source_tier": source_tier,
            "delete_source": false,
        });
        match enqueuer.enqueue_job("tier_replicate", &payload, 10).await {
            Ok(id) => Some(id),
            Err(err) => {
                warn!(tier = %target_tier, error = %err, "could not enqueue replication");
                None
            }
        }
    }

    // ----------------------------------------------------------------- reads

    /// Open a blob for reading with failover across replicas.
    ///
    /// The first replica is opened and size-checked before this returns, so a
    /// caller can send response headers knowing the body can start.
    pub async fn get(&self, blob_hash: &str, range: Option<ByteRange>) -> Result<BlobReader> {
        let Some((plans, start, end)) = self.open_read(blob_hash, range, true).await? else {
            return Ok(Box::pin(tokio::io::empty()));
        };

        // Best-effort access timestamp; never fail a read for bookkeeping.
        if let Err(err) = blobs::touch(&self.pool, blob_hash, now_ms()).await {
            debug!(error = %err, "could not update last_accessed_at");
        }

        let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(READ_CHANNEL_DEPTH);
        tokio::spawn(failover_pump(FailoverParams {
            plans,
            start,
            end,
            blob_hash: blob_hash.to_string(),
            pool: self.pool.clone(),
            enqueuer: self.enqueuer.clone(),
            health: self.health.clone(),
            tx,
        }));

        Ok(Box::pin(StreamReader::new(ReceiverStream::new(rx))))
    }

    /// Fail now if [`Self::get`] would fail to start (same replica checks, no
    /// body read). Used by `HEAD`, which must not advertise a length for bytes
    /// no replica can serve.
    pub async fn check_readable(&self, blob_hash: &str) -> Result<()> {
        self.open_read(blob_hash, None, false).await.map(|_| ())
    }

    /// Validate the range, pick readable tiers and preflight them. `None`
    /// means the range is empty and nothing needs reading.
    async fn open_read(
        &self,
        blob_hash: &str,
        range: Option<ByteRange>,
        open_stream: bool,
    ) -> Result<Option<(Vec<ReplicaPlan>, u64, u64)>> {
        let blob = blobs::get(&self.pool, blob_hash)
            .await?
            .ok_or_else(|| StorageError::NotFound(blob_hash.to_string()))?;

        let size = u64::try_from(blob.size_bytes).unwrap_or(0);
        let (start, end) = match range {
            Some(range) => {
                if range.end > size {
                    return Err(StorageError::InvalidRange(format!(
                        "range {} exceeds blob size {size}",
                        range
                    )));
                }
                (range.start, range.end)
            }
            None => (0, size),
        };
        if end < start {
            return Err(StorageError::InvalidRange(
                "range end is before start".to_string(),
            ));
        }
        if start == end {
            return Ok(None);
        }

        let candidates = replicas::read_candidates(&self.pool, blob_hash).await?;
        if candidates.is_empty() {
            return Err(self.no_readable_replica(blob_hash).await);
        }

        let healthy_tiers: HashMap<String, bool> = self
            .health
            .read()
            .iter()
            .map(|(name, snapshot)| (name.clone(), snapshot.healthy))
            .collect();

        let mut plans = Vec::new();
        for candidate in candidates {
            let Some(runtime) = self.tiers.get(&candidate.tier) else {
                continue;
            };
            if !runtime.config.readable {
                continue;
            }
            if !healthy_tiers.get(&candidate.tier).copied().unwrap_or(true) {
                debug!(tier = %candidate.tier, "skipping unhealthy tier for read");
                continue;
            }
            plans.push(ReplicaPlan {
                tier: candidate.tier,
                key: candidate.backend_key,
                backend: runtime.backend.clone(),
                opened: None,
            });
        }

        if plans.is_empty() {
            return Err(StorageError::NoReplica(format!(
                "{blob_hash} (no healthy replica)"
            )));
        }

        // Callers send `Content-Length` and headers as soon as this returns, so
        // prove now that some replica exists at the right size and opens.
        let range = ByteRange::new(start, end)?;
        let plans = self
            .preflight(blob_hash, size, range, open_stream, plans)
            .await?;
        Ok(Some((plans, start, end)))
    }

    /// Pick the first replica that has the expected size and opens for `range`,
    /// and hand that open stream to the pump so no byte is read twice. With
    /// `open_stream = false` only existence and size are checked.
    ///
    /// Replicas whose object is missing or the wrong size are marked corrupt
    /// (as a failed read would) and dropped; replicas that fail for another
    /// reason (a backend outage) stay in the list as later fallbacks. When
    /// nothing opens the read fails *here*, before any response header exists:
    /// [`StorageError::ReplicaMissing`] if every replica is definitely gone,
    /// [`StorageError::NoReplica`] if at least one failed transiently.
    async fn preflight(
        &self,
        blob_hash: &str,
        size: u64,
        range: ByteRange,
        open_stream: bool,
        plans: Vec<ReplicaPlan>,
    ) -> Result<Vec<ReplicaPlan>> {
        let mut chosen: Option<ReplicaPlan> = None;
        let mut rest = Vec::new();
        let mut transient = Vec::new();
        let mut gone = 0usize;
        for mut plan in plans {
            if chosen.is_some() {
                rest.push(plan);
                continue;
            }
            let head = plan.backend.head(&plan.key).await;
            let failure = match head {
                Ok(Some(meta)) if meta.size == size && !open_stream => {
                    chosen = Some(plan);
                    continue;
                }
                Ok(Some(meta)) if meta.size == size => {
                    let opened = plan.backend.get_stream(&plan.key, Some(range)).await;
                    match opened {
                        Ok(stream) => {
                            plan.opened = Some(stream);
                            chosen = Some(plan);
                            continue;
                        }
                        Err(err) if is_missing(&err) => Failure::Gone(err.to_string()),
                        Err(err) => Failure::Transient(err.to_string()),
                    }
                }
                Ok(Some(meta)) => Failure::Gone(format!(
                    "size mismatch: expected {size} bytes, found {}",
                    meta.size
                )),
                Ok(None) => Failure::Gone("object is missing from the tier".to_string()),
                Err(err) => Failure::Transient(err.to_string()),
            };
            match failure {
                Failure::Gone(message) => {
                    gone += 1;
                    warn!(
                        tier = %plan.tier,
                        blob = %blob_hash,
                        error = %message,
                        "replica failed preflight"
                    );
                    mark_corrupt(
                        &self.pool,
                        &self.enqueuer,
                        &self.health,
                        blob_hash,
                        &plan.tier,
                        &message,
                    )
                    .await;
                }
                Failure::Transient(message) => {
                    transient.push(format!("{}: {message}", plan.tier));
                    rest.push(plan);
                }
            }
        }
        match chosen {
            Some(plan) => {
                let mut ordered = Vec::with_capacity(rest.len() + 1);
                ordered.push(plan);
                ordered.extend(rest);
                Ok(ordered)
            }
            None if transient.is_empty() && gone > 0 => {
                Err(StorageError::ReplicaMissing(blob_hash.to_string()))
            }
            None => Err(StorageError::NoReplica(format!(
                "{blob_hash} ({})",
                transient.join("; ")
            ))),
        }
    }

    /// Why a blob has no readable candidate: replicas that were all marked
    /// corrupt or missing are a definite loss, anything else is `NoReplica`.
    async fn no_readable_replica(&self, blob_hash: &str) -> StorageError {
        match replicas::list_for_blob(&self.pool, blob_hash).await {
            Ok(rows)
                if !rows.is_empty()
                    && rows
                        .iter()
                        .all(|row| matches!(row.state.as_str(), "corrupt" | "missing")) =>
            {
                StorageError::ReplicaMissing(blob_hash.to_string())
            }
            _ => StorageError::NoReplica(blob_hash.to_string()),
        }
    }

    // -------------------------------------------------------------- integrity

    /// Recompute a replica's digest and update its state.
    pub async fn verify_replica(&self, blob_hash: &str, tier: &str) -> Result<bool> {
        let blob = blobs::get(&self.pool, blob_hash)
            .await?
            .ok_or_else(|| StorageError::NotFound(blob_hash.to_string()))?;
        let runtime = self.tier(tier)?;
        let key = blob_key(blob_hash)?;
        let ok = integrity::verify_object(
            runtime.backend.as_ref(),
            &key,
            u64::try_from(blob.size_bytes).unwrap_or(0),
            blob_hash,
        )
        .await?;
        replicas::mark_verified(&self.pool, blob_hash, tier, ok, now_ms()).await?;
        Ok(ok)
    }

    // ------------------------------------------------------------------ tiers

    /// Probe one tier with a canary and refresh its health.
    pub async fn probe_tier(&self, tier: &str) -> Result<()> {
        let runtime = self.tier(tier)?;
        let result = runtime.backend.probe().await;
        let error = result.as_ref().err().map(|err| err.to_string());
        self.update_health(tier, result.is_ok(), error);
        result
    }

    /// Probe every tier; never fails as a whole.
    pub async fn probe_tiers(&self) -> Vec<TierProbeReport> {
        let mut reports = Vec::new();
        for runtime in self.tiers.values() {
            let started = Instant::now();
            let result = tokio::time::timeout(PROBE_TIMEOUT, runtime.backend.probe()).await;
            let (healthy, error) = match result {
                Ok(Ok(())) => (true, None),
                Ok(Err(err)) => (false, Some(err.to_string())),
                Err(_) => (false, Some("probe timed out".to_string())),
            };
            self.update_health(&runtime.config.name, healthy, error.clone());
            let used_bytes = runtime.backend.used_bytes().await.ok().flatten();
            reports.push(TierProbeReport {
                tier: runtime.config.name.clone(),
                healthy,
                error,
                used_bytes,
                latency_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            });
        }
        reports
    }

    /// Readiness: DB reachable and at least one writable tier healthy.
    pub async fn readiness(&self) -> ReadinessReport {
        let db_ok = localwayback_core::db::health(&self.pool).await.is_ok();
        let mut views = Vec::new();
        let now = now_ms();

        for runtime in self.tiers.values() {
            let snapshot = self
                .health
                .read()
                .get(&runtime.config.name)
                .cloned()
                .unwrap_or_default();
            let stale = snapshot.last_checked_ms == 0
                || now.saturating_sub(snapshot.last_checked_ms) > HEALTH_TTL_MS;

            let (healthy, error) = if stale {
                let result = tokio::time::timeout(PROBE_TIMEOUT, runtime.backend.probe()).await;
                let (healthy, error) = match result {
                    Ok(Ok(())) => (true, None),
                    Ok(Err(err)) => (false, Some(err.to_string())),
                    Err(_) => (false, Some("probe timed out".to_string())),
                };
                self.update_health(&runtime.config.name, healthy, error.clone());
                (healthy, error)
            } else {
                (snapshot.healthy, snapshot.last_error)
            };

            views.push(TierHealthView {
                tier: runtime.config.name.clone(),
                healthy,
                writable: runtime.config.writable,
                readable: runtime.config.readable,
                error,
            });
        }

        let writable_healthy = views.iter().any(|view| view.writable && view.healthy);
        ReadinessReport {
            ready: db_ok && writable_healthy,
            db_ok,
            tiers: views,
        }
    }

    // --------------------------------------------------------------- eviction

    /// Evict unpinned, multi-replica blobs until the tier falls below its low
    /// watermark. Only runs when `max_bytes` and both watermarks are set.
    pub async fn evict_to_watermark(&self, tier: &str) -> Result<EvictionReport> {
        let runtime = self.tier(tier)?;
        let max_bytes = runtime.config.max_bytes.ok_or_else(|| {
            StorageError::Config(format!(
                "tier {tier} has no max_bytes; watermark eviction disabled"
            ))
        })?;
        let high_pct =
            runtime.config.high_watermark_pct.ok_or_else(|| {
                StorageError::Config(format!("tier {tier} has no high_watermark_pct"))
            })? as i64;
        let low_pct =
            runtime.config.low_watermark_pct.ok_or_else(|| {
                StorageError::Config(format!("tier {tier} has no low_watermark_pct"))
            })? as i64;

        let max_bytes = i64::try_from(max_bytes).unwrap_or(i64::MAX);
        let high = max_bytes.saturating_mul(high_pct) / 100;
        let low = max_bytes.saturating_mul(low_pct) / 100;

        let used_before = replicas::tier_used_bytes(&self.pool, tier).await?;
        let mut used = used_before;
        let mut evicted = 0u64;
        let mut freed = 0i64;
        let mut skipped = 0u64;

        if used <= high {
            return Ok(EvictionReport {
                tier: tier.to_string(),
                used_before,
                used_after: used,
                high_watermark_bytes: high,
                low_watermark_bytes: low,
                evicted: 0,
                freed_bytes: 0,
                skipped: 0,
            });
        }

        info!(tier, used, high, low, "starting watermark eviction");

        while used > low {
            let candidates = replicas::eviction_candidates(&self.pool, tier, 100).await?;
            if candidates.is_empty() {
                break;
            }
            let mut progressed = false;

            for candidate in candidates {
                if used <= low {
                    break;
                }
                replicas::set_state(
                    &self.pool,
                    &candidate.blob_hash,
                    tier,
                    ReplicaState::Evicting,
                    None,
                    now_ms(),
                )
                .await?;

                let now = now_ms();
                let trash_key = trash_key_for(&candidate.backend_key, now);
                let expires_at = now.saturating_add(
                    i64::from(self.trash_retention_days).saturating_mul(24 * 60 * 60 * 1000),
                );

                match runtime
                    .backend
                    .move_object(&candidate.backend_key, &trash_key)
                    .await
                {
                    Ok(()) => {
                        trash::insert(
                            &self.pool,
                            &candidate.blob_hash,
                            tier,
                            &candidate.backend_key,
                            &trash_key,
                            u64::try_from(candidate.size_bytes).ok(),
                            now,
                            expires_at,
                        )
                        .await?;
                        replicas::set_state(
                            &self.pool,
                            &candidate.blob_hash,
                            tier,
                            ReplicaState::Missing,
                            None,
                            now,
                        )
                        .await?;
                        audit::append(
                            &self.pool,
                            "system",
                            "replica.evict",
                            Some("blob"),
                            Some(&candidate.blob_hash),
                            Some(&format!(
                                "{{\"tier\":\"{tier}\",\"bytes\":{},\"trash_key\":\"{trash_key}\"}}",
                                candidate.size_bytes
                            )),
                            None,
                        )
                        .await?;
                        used = used.saturating_sub(candidate.size_bytes);
                        freed = freed.saturating_add(candidate.size_bytes);
                        evicted += 1;
                        progressed = true;
                    }
                    Err(err) => {
                        warn!(tier, blob = %candidate.blob_hash, error = %err, "eviction to trash failed");
                        replicas::set_state(
                            &self.pool,
                            &candidate.blob_hash,
                            tier,
                            ReplicaState::Corrupt,
                            Some(&err.to_string()),
                            now_ms(),
                        )
                        .await?;
                        skipped += 1;
                    }
                }
            }

            if !progressed {
                break;
            }
        }

        info!(tier, evicted, freed, used, "watermark eviction finished");
        Ok(EvictionReport {
            tier: tier.to_string(),
            used_before,
            used_after: used,
            high_watermark_bytes: high,
            low_watermark_bytes: low,
            evicted,
            freed_bytes: freed,
            skipped,
        })
    }

    /// Purge trash objects whose retention expired. Never touches live data.
    pub async fn purge_trash(&self, limit: i64) -> Result<PurgeReport> {
        let now = now_ms();
        let rows = trash::expired(&self.pool, now, limit.clamp(1, 10_000)).await?;
        let mut report = PurgeReport::default();
        for row in rows {
            report.examined += 1;
            let result = match self.tier(&row.tier) {
                Ok(runtime) => runtime.backend.delete(&row.trash_key).await,
                Err(err) => Err(err),
            };
            match result {
                Ok(()) => {
                    trash::mark_purged(&self.pool, &row.id, now, None).await?;
                    audit::append(
                        &self.pool,
                        "system",
                        "trash.purge",
                        Some("blob"),
                        Some(&row.blob_hash),
                        Some(&format!(
                            "{{\"tier\":\"{}\",\"trash_key\":\"{}\"}}",
                            row.tier, row.trash_key
                        )),
                        None,
                    )
                    .await?;
                    report.purged += 1;
                }
                Err(err) => {
                    warn!(tier = %row.tier, error = %err, "could not purge trash object");
                    trash::mark_purged(&self.pool, &row.id, now, Some(&err.to_string())).await?;
                    report.failed += 1;
                }
            }
        }
        Ok(report)
    }

    /// Number of trash objects awaiting purge.
    pub async fn trash_pending(&self) -> Result<i64> {
        trash::pending_count(&self.pool)
            .await
            .map_err(StorageError::from)
    }

    // ---------------------------------------------------------------- helpers

    fn update_health(&self, tier: &str, healthy: bool, error: Option<String>) {
        let mut guard = self.health.write();
        let snapshot = guard.entry(tier.to_string()).or_default();
        snapshot.last_checked_ms = now_ms();
        if healthy {
            snapshot.healthy = true;
            snapshot.consecutive_failures = 0;
            snapshot.last_error = None;
        } else {
            snapshot.consecutive_failures = snapshot.consecutive_failures.saturating_add(1);
            snapshot.healthy = false;
            snapshot.last_error = error;
        }
    }
}

// ------------------------------------------------------------------ failover

struct ReplicaPlan {
    tier: String,
    key: String,
    backend: Arc<dyn StorageBackend>,
    /// Stream already opened (and size-checked) by [`StorageRouter::preflight`].
    opened: Option<BlobReader>,
}

enum Failure {
    Gone(String),
    Transient(String),
}

fn is_missing(err: &StorageError) -> bool {
    match err {
        StorageError::NotFound(_) => true,
        StorageError::Io(err) => err.kind() == io::ErrorKind::NotFound,
        _ => false,
    }
}

struct FailoverParams {
    plans: Vec<ReplicaPlan>,
    start: u64,
    end: u64,
    blob_hash: String,
    pool: SqlitePool,
    enqueuer: Option<Arc<dyn JobEnqueuer>>,
    health: Arc<RwLock<HashMap<String, HealthSnapshot>>>,
    tx: mpsc::Sender<io::Result<Bytes>>,
}

async fn failover_pump(params: FailoverParams) {
    let FailoverParams {
        mut plans,
        start,
        end,
        blob_hash,
        pool,
        enqueuer,
        health,
        tx,
    } = params;

    let expected = end.saturating_sub(start);
    let mut delivered = 0u64;
    let mut last_error: Option<String> = None;

    for plan in &mut plans {
        let remaining_start = start.saturating_add(delivered);
        if remaining_start >= end {
            break;
        }
        let Ok(range) = ByteRange::new(remaining_start, end) else {
            break;
        };

        let opened = match plan.opened.take() {
            Some(stream) if delivered == 0 => Ok(stream),
            _ => plan.backend.get_stream(&plan.key, Some(range)).await,
        };
        let mut stream = match opened {
            Ok(stream) => stream,
            Err(err) => {
                last_error = Some(format!("{}: {err}", plan.tier));
                mark_corrupt(
                    &pool,
                    &enqueuer,
                    &health,
                    &blob_hash,
                    &plan.tier,
                    &err.to_string(),
                )
                .await;
                continue;
            }
        };

        let mut buffer = vec![0u8; STREAM_CHUNK];
        let mut failed = false;
        loop {
            match stream.read(&mut buffer).await {
                Ok(0) => break,
                Ok(n) => {
                    let n_u64 = n as u64;
                    if delivered.saturating_add(n_u64) > expected {
                        let message = format!(
                            "{} returned more than the expected {expected} bytes",
                            plan.tier
                        );
                        last_error = Some(message.clone());
                        mark_corrupt(&pool, &enqueuer, &health, &blob_hash, &plan.tier, &message)
                            .await;
                        failed = true;
                        break;
                    }
                    if tx
                        .send(Ok(Bytes::copy_from_slice(&buffer[..n])))
                        .await
                        .is_err()
                    {
                        // Client disconnected; not a backend fault.
                        return;
                    }
                    delivered = delivered.saturating_add(n_u64);
                }
                Err(err) => {
                    last_error = Some(format!("{}: {err}", plan.tier));
                    mark_corrupt(
                        &pool,
                        &enqueuer,
                        &health,
                        &blob_hash,
                        &plan.tier,
                        &err.to_string(),
                    )
                    .await;
                    failed = true;
                    break;
                }
            }
        }

        if failed {
            continue;
        }
        if delivered == expected {
            note_success(&health, &plan.tier);
            return;
        }

        let message = format!(
            "{} stream ended after {} of {expected} bytes",
            plan.tier, delivered
        );
        last_error = Some(message.clone());
        mark_corrupt(&pool, &enqueuer, &health, &blob_hash, &plan.tier, &message).await;
    }

    let _ = tx
        .send(Err(io::Error::other(format!(
            "all replicas failed for blob {blob_hash}: {}",
            last_error.unwrap_or_else(|| "no replica available".to_string())
        ))))
        .await;
}

async fn mark_corrupt(
    pool: &SqlitePool,
    enqueuer: &Option<Arc<dyn JobEnqueuer>>,
    health: &Arc<RwLock<HashMap<String, HealthSnapshot>>>,
    blob_hash: &str,
    tier: &str,
    error: &str,
) {
    if let Err(err) = replicas::set_state(
        pool,
        blob_hash,
        tier,
        ReplicaState::Corrupt,
        Some(error),
        now_ms(),
    )
    .await
    {
        warn!(tier, blob = %blob_hash, error = %err, "could not mark replica corrupt");
    }

    if let Some(snapshot) = health.write().get_mut(tier) {
        snapshot.consecutive_failures = snapshot.consecutive_failures.saturating_add(1);
        snapshot.last_error = Some(error.to_string());
        snapshot.last_checked_ms = now_ms();
        if snapshot.consecutive_failures >= TIER_UNHEALTHY_AFTER {
            snapshot.healthy = false;
        }
    }

    if let Some(enqueuer) = enqueuer {
        let payload = serde_json::json!({
            "blob_hash": blob_hash,
            "tier": tier,
            "reason": error,
        });
        if let Err(err) = enqueuer.enqueue_job("blob_heal", &payload, 50).await {
            warn!(tier, blob = %blob_hash, error = %err, "could not enqueue heal job");
        }
    }
}

fn note_success(health: &Arc<RwLock<HashMap<String, HealthSnapshot>>>, tier: &str) {
    if let Some(snapshot) = health.write().get_mut(tier) {
        snapshot.healthy = true;
        snapshot.consecutive_failures = 0;
        snapshot.last_error = None;
        snapshot.last_checked_ms = now_ms();
    }
}

/// Hash a reader while writing it to a staging cursor; used by tests.
pub async fn digest_stream(mut reader: BlobReader) -> Result<(String, String, u64)> {
    let mut hasher = DualHasher::new();
    let mut buffer = vec![0u8; STREAM_CHUNK];
    loop {
        let n = reader.read(&mut buffer).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    let digests = hasher.finish();
    Ok((digests.blake3_hex, digests.sha256_hex, digests.bytes))
}

/// `trash/<YYYY-MM-DD>/<original key>` for an evicted object.
fn trash_key_for(backend_key: &str, now_ms: i64) -> String {
    format!(
        "trash/{}/{}",
        trash_date(now_ms),
        backend_key.trim_start_matches('/')
    )
}

pub(crate) fn trash_date(now_ms: i64) -> String {
    let seconds = now_ms.div_euclid(1000);
    match time::OffsetDateTime::from_unix_timestamp(seconds) {
        Ok(datetime) => format!(
            "{:04}-{:02}-{:02}",
            datetime.year(),
            u8::from(datetime.month()),
            datetime.day()
        ),
        Err(_) => "unknown".to_string(),
    }
}
