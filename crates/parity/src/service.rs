//! PAR2-style parity engine (§6.5).
//!
//! A set splits one blob into `data_shards` equal chunks and writes
//! `parity_shards` Reed–Solomon parity chunks beside it. Shards are ordinary
//! content-addressed blobs: they are placed, replicated and read through the
//! same [`StorageRouter`] as every other blob, so parity is not a second
//! storage tier and needs no special reader.
//!
//! Safety rules enforced here:
//!
//! * The source blob is never deleted, truncated or replaced. Repair may write
//!   it back when it is missing, but only after the reconstructed bytes hash to
//!   the recorded `blake3`.
//! * A set's `state` describes its shards only. `blobs` / `blob_replicas` stay
//!   the single source of health truth, so parity can never mark a blob healthy.
//! * Every mutation writes through the router (`put`), which stages, fsyncs and
//!   atomically renames on the local backend.
//! * With `parity.enabled = false` every mutation refuses before touching disk.

use std::collections::HashSet;
use std::io;
use std::sync::Arc;

use localwayback_core::config::ParityConfig;
use localwayback_core::domain::ParityState;
use localwayback_core::ids::{new_id, now_ms};
use localwayback_core::repos::audit;
use localwayback_core::repos::parity::{
    self as repo, NewParitySet, NewParityShard, ParitySetRecord, ParityShardRecord,
};
use localwayback_core::repos::{blobs, collections, replicas};
use localwayback_storage::StorageError;
use localwayback_storage::router::StorageRouter;
use serde::{Deserialize, Serialize};
use sqlx::AnyPool;
use tokio::io::AsyncReadExt;
use tracing::{info, warn};

use crate::error::{ParityError, Result};
use crate::rs::RsCode;
use crate::shards;

/// Placement key used for shard blobs. Shards follow the default placement
/// rule; they are not pinned to the tier that holds the source.
pub const SHARD_PLACEMENT: &str = "default";

const READ_CHUNK: usize = 64 * 1024;

/// Ask to create a parity set.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CreateRequest {
    /// Full or unique-prefix BLAKE3 hash of the blob.
    pub blob_hash: String,
    /// Optional collection slug recorded as the reason for the parity cost.
    #[serde(default)]
    pub collection: Option<String>,
}

/// What `create` would do, without writing anything.
#[derive(Debug, Clone, Serialize)]
pub struct ParityPlan {
    pub blob_hash: String,
    pub size_bytes: u64,
    pub data_shards: usize,
    pub parity_shards: usize,
    pub shard_bytes: u64,
    pub shards_total: usize,
    /// Bytes written for all shards (including parity), before dedupe.
    pub stored_bytes: u64,
    /// Set id when parity already exists for this blob.
    pub existing_set: Option<String>,
}

/// Result of a successful (or idempotent) create.
#[derive(Debug, Clone, Serialize)]
pub struct CreateOutcome {
    pub set: ParitySetRecord,
    pub created: bool,
    pub stored_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShardStatus {
    pub index: usize,
    pub is_parity: bool,
    pub blob_hash: String,
    pub size: u64,
    pub present: bool,
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VerifyReport {
    pub set_id: String,
    pub blob_hash: String,
    pub state: ParityState,
    pub data_shards: usize,
    pub parity_shards: usize,
    pub present: usize,
    pub lost: usize,
    pub repairable: bool,
    pub shards: Vec<ShardStatus>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RepairReport {
    pub set_id: String,
    pub blob_hash: String,
    pub state: ParityState,
    pub dry_run: bool,
    pub lost: usize,
    /// Shard indexes that were (or would be) rewritten.
    pub rebuilt_shards: Vec<usize>,
    /// True when the source blob itself was (or would be) written back.
    pub source_restored: bool,
    pub bytes_written: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeleteReport {
    pub set_id: String,
    pub blob_hash: String,
    /// Shard blobs whose replicas were released. The source is never included.
    pub released_blobs: Vec<String>,
}

/// A shard probe result.
struct ShardSlot {
    index: usize,
    is_parity: bool,
    expected_hash: String,
    expected_size: u64,
    bytes: Option<Vec<u8>>,
    problem: Option<String>,
}

/// The parity engine. Cheap to build; holds the router and the validated
/// `[parity]` section.
pub struct ParityService {
    config: ParityConfig,
    router: Arc<StorageRouter>,
}

impl ParityService {
    pub fn new(config: ParityConfig, router: Arc<StorageRouter>) -> Self {
        Self { config, router }
    }

    pub fn config(&self) -> &ParityConfig {
        &self.config
    }

    pub fn enabled(&self) -> bool {
        self.config.enabled
    }

    fn pool(&self) -> &AnyPool {
        self.router.pool()
    }

    fn ensure_enabled(&self) -> Result<()> {
        if self.config.enabled {
            Ok(())
        } else {
            Err(ParityError::Disabled)
        }
    }

    // --------------------------------------------------------------- planning

    /// Check eligibility and report the shard geometry. Reads metadata only.
    pub async fn plan(&self, request: &CreateRequest) -> Result<ParityPlan> {
        self.ensure_enabled()?;
        let blob_hash = self.resolve_blob_hash(&request.blob_hash).await?;
        let blob = blobs::get(self.pool(), &blob_hash)
            .await?
            .ok_or_else(|| ParityError::NotFound(blob_hash.clone()))?;
        let size = u64::try_from(blob.size_bytes).unwrap_or(0);
        let shard_bytes = self.chunk_bytes(size)?;
        let existing = repo::for_blob(self.pool(), &blob_hash).await?;
        let total = self
            .config
            .data_shards
            .saturating_add(self.config.parity_shards);
        Ok(ParityPlan {
            blob_hash,
            size_bytes: size,
            data_shards: self.config.data_shards,
            parity_shards: self.config.parity_shards,
            shard_bytes,
            shards_total: total,
            stored_bytes: shard_bytes.saturating_mul(total as u64),
            existing_set: existing.map(|set| set.id),
        })
    }

    fn chunk_bytes(&self, size: u64) -> Result<u64> {
        if size == 0 {
            return Err(ParityError::Invalid(
                "an empty blob has no bytes to protect".to_string(),
            ));
        }
        if size > self.config.max_blob_bytes {
            return Err(ParityError::TooLarge {
                size,
                limit: self.config.max_blob_bytes,
            });
        }
        let shards_count = u64::try_from(self.config.data_shards).unwrap_or(u64::MAX);
        let chunk = size.div_ceil(shards_count.max(1));
        if chunk > self.config.shard_max_bytes {
            return Err(ParityError::ShardTooLarge {
                shard: chunk,
                limit: self.config.shard_max_bytes,
            });
        }
        Ok(chunk)
    }

    // ----------------------------------------------------------------- create

    /// Create a set, or return the existing one. Idempotent per blob.
    pub async fn create(&self, request: &CreateRequest, actor: &str) -> Result<CreateOutcome> {
        self.ensure_enabled()?;
        let plan = self.plan(request).await?;

        if let Some(existing) = repo::for_blob(self.pool(), &plan.blob_hash).await? {
            if existing.parity_state()? != ParityState::Failed {
                return Ok(CreateOutcome {
                    set: existing,
                    created: false,
                    stored_bytes: plan.stored_bytes,
                });
            }
            // A failed creation is retryable: drop its partial rows, release
            // any shard blobs they uniquely owned, and build the set again.
            self.release_set(&existing).await?;
            self.audit(
                actor,
                "parity.create_retry",
                &existing.id,
                serde_json::json!({
                    "blob_hash": plan.blob_hash.clone(),
                }),
            )
            .await?;
        }

        let collection_id = match request.collection.as_deref() {
            Some(slug) => {
                let collection = collections::get_by_slug(self.pool(), slug)
                    .await?
                    .ok_or_else(|| ParityError::NotFound(format!("collection {slug}")))?;
                Some(collection.id)
            }
            None => None,
        };

        let code = RsCode::new(self.config.data_shards, self.config.parity_shards)?;
        let size = plan.size_bytes;
        let chunk = plan.shard_bytes;

        let bytes = self.read_verified_blob(&plan.blob_hash, size).await?;
        let data_shards = shards::split(&bytes, code.data_shards(), usize_from(chunk)?);
        drop(bytes);
        let parity = code.encode(&data_shards)?;

        // Content-addressed shards of repetitive data can be byte-identical.
        // They would collapse to one blob, so losing it would lose several
        // shards at once and the nominal parity count would be a lie.
        let mut seen = HashSet::new();
        for shard in data_shards.iter().chain(parity.iter()) {
            if !seen.insert(blake3::hash(shard)) {
                return Err(ParityError::Invalid(
                    "shards are not distinct (the blob is too repetitive); \
                     parity would collapse into fewer stored blobs"
                        .to_string(),
                ));
            }
        }

        let set_id = new_id();
        repo::insert_set(
            self.pool(),
            &NewParitySet {
                id: set_id.clone(),
                blob_hash: plan.blob_hash.clone(),
                collection_id,
                data_shards: code.data_shards(),
                parity_shards: code.parity_shards(),
                shard_bytes: chunk,
                total_bytes: size,
            },
            now_ms(),
        )
        .await?;

        let outcome = async {
            let mut stored = 0u64;
            for index in 0..code.total_shards() {
                let shard_bytes = if index < code.data_shards() {
                    &data_shards[index]
                } else {
                    &parity[index - code.data_shards()]
                };
                let hash = self.write_shard(shard_bytes).await?;
                repo::insert_shard(
                    self.pool(),
                    &set_id,
                    &NewParityShard {
                        id: new_id(),
                        shard_index: index,
                        is_parity: localwayback_core::db::DbBool(index >= code.data_shards()),
                        size: chunk,
                        blob_hash: hash,
                    },
                    now_ms(),
                )
                .await?;
                stored = stored.saturating_add(chunk);
            }
            repo::set_state(self.pool(), &set_id, ParityState::Ready, now_ms()).await?;
            Ok::<u64, ParityError>(stored)
        }
        .await;

        let stored_bytes = match outcome {
            Ok(stored) => stored,
            Err(err) => {
                // Leave the row for the operator to inspect; nothing was
                // deleted and the source blob is untouched.
                if let Err(state_err) =
                    repo::set_state(self.pool(), &set_id, ParityState::Failed, now_ms()).await
                {
                    warn!(set = %set_id, error = %state_err, "could not mark parity set failed");
                }
                if let Err(audit_err) = self
                    .audit(
                        actor,
                        "parity.create_failed",
                        &set_id,
                        serde_json::json!({
                            "blob_hash": plan.blob_hash,
                            "error": err.to_string(),
                        }),
                    )
                    .await
                {
                    warn!(set = %set_id, error = %audit_err, "could not audit failed parity create");
                }
                return Err(err);
            }
        };

        let set = repo::get(self.pool(), &set_id)
            .await?
            .ok_or_else(|| ParityError::NotFound(set_id.clone()))?;
        self.audit(
            actor,
            "parity.create",
            &set_id,
            serde_json::json!({
                "blob_hash": plan.blob_hash.clone(),
                "data_shards": code.data_shards(),
                "parity_shards": code.parity_shards(),
                "shard_bytes": chunk,
                "total_bytes": size,
                "stored_bytes": stored_bytes,
            }),
        )
        .await?;
        info!(set = %set_id, blob = %plan.blob_hash, shards = code.total_shards(), "parity set created");

        Ok(CreateOutcome {
            set,
            created: true,
            stored_bytes,
        })
    }

    // ----------------------------------------------------------------- verify

    /// Re-read every shard, check its digest, and (when the data shards
    /// survive) recompute the parity shards. `dry_run` reports the verdict
    /// without updating the recorded state.
    pub async fn verify(
        &self,
        reference: &str,
        dry_run: bool,
        actor: &str,
    ) -> Result<VerifyReport> {
        self.ensure_enabled()?;
        let set = self.resolve_set(reference).await?;
        let code = self.code_for(&set)?;
        let mut slots = self.load_slots(&set, &code).await?;
        self.cross_check_parity(&code, &mut slots)?;

        let lost = slots.iter().filter(|slot| slot.bytes.is_none()).count();
        let state = state_for(lost, code.parity_shards());
        if !dry_run && !matches!(set.parity_state()?, ParityState::Repairing) {
            repo::set_state(self.pool(), &set.id, state, now_ms()).await?;
        }

        let report = VerifyReport {
            set_id: set.id.clone(),
            blob_hash: set.blob_hash.clone(),
            state,
            data_shards: code.data_shards(),
            parity_shards: code.parity_shards(),
            present: slots.len().saturating_sub(lost),
            lost,
            repairable: lost <= code.parity_shards(),
            shards: slots.iter().map(shard_status).collect(),
        };
        if !dry_run {
            self.audit(
                actor,
                "parity.verify",
                &set.id,
                serde_json::json!({
                    "state": state.as_str(),
                    "lost": lost,
                    "repairable": report.repairable,
                }),
            )
            .await?;
        }
        Ok(report)
    }

    // ----------------------------------------------------------------- repair

    /// Reconstruct lost shards from surviving ones and write them back. Refuses
    /// when more than `parity_shards` shards are gone. `dry_run` reports the
    /// same plan without writing.
    pub async fn repair(
        &self,
        reference: &str,
        dry_run: bool,
        actor: &str,
    ) -> Result<RepairReport> {
        self.ensure_enabled()?;
        let set = self.resolve_set(reference).await?;
        if set.parity_state()?.is_incomplete() {
            return Err(ParityError::Incomplete(set.state.clone()));
        }
        let code = self.code_for(&set)?;
        let chunk = usize_from(u64::try_from(set.shard_bytes).unwrap_or(0))?;

        let mut slots = self.load_slots(&set, &code).await?;
        self.cross_check_parity(&code, &mut slots)?;
        let lost = slots.iter().filter(|slot| slot.bytes.is_none()).count();

        if lost > code.parity_shards() {
            if !dry_run {
                repo::set_state(self.pool(), &set.id, ParityState::Failed, now_ms()).await?;
                self.audit(
                    actor,
                    "parity.repair_refused",
                    &set.id,
                    serde_json::json!({
                        "lost": lost,
                        "parity_shards": code.parity_shards(),
                    }),
                )
                .await?;
            }
            return Err(ParityError::TooManyLosses {
                lost,
                parity: code.parity_shards(),
            });
        }

        // The source blob is checked on every repair: rebuilding shards while
        // the blob itself is gone would be pointless.
        let source_intact = self.source_is_intact(&set).await?;
        let rebuilt: Vec<usize> = slots
            .iter()
            .filter(|slot| slot.bytes.is_none())
            .map(|slot| slot.index)
            .collect();

        if rebuilt.is_empty() && source_intact {
            let report = RepairReport {
                set_id: set.id.clone(),
                blob_hash: set.blob_hash.clone(),
                state: set.parity_state()?,
                dry_run,
                lost: 0,
                rebuilt_shards: Vec::new(),
                source_restored: false,
                bytes_written: 0,
            };
            if !dry_run && set.parity_state()? != ParityState::Ready {
                repo::set_state(self.pool(), &set.id, ParityState::Ready, now_ms()).await?;
            }
            return Ok(report);
        }

        let data_shards: Vec<Vec<u8>> = if lost == 0 {
            slots
                .iter()
                .take(code.data_shards())
                .filter_map(|slot| slot.bytes.clone())
                .collect()
        } else {
            let survivors: Vec<(usize, Vec<u8>)> = slots
                .iter()
                .filter_map(|slot| slot.bytes.clone().map(|bytes| (slot.index, bytes)))
                .collect();
            if survivors.len() < code.data_shards() {
                return Err(ParityError::InsufficientShards {
                    have: survivors.len(),
                    need: code.data_shards(),
                });
            }
            code.decode(&survivors, chunk)?
        };
        if data_shards.len() != code.data_shards() {
            return Err(ParityError::InsufficientShards {
                have: data_shards.len(),
                need: code.data_shards(),
            });
        }

        let bytes = shards::assemble(&data_shards, u64::try_from(set.total_bytes).unwrap_or(0));
        let rebuilt_hash = blake3::hash(&bytes).to_hex().to_string();
        if rebuilt_hash != set.blob_hash {
            if !dry_run {
                repo::set_state(self.pool(), &set.id, ParityState::Failed, now_ms()).await?;
            }
            return Err(ParityError::Inconsistent(
                set.id.clone(),
                format!(
                    "surviving shards reconstruct {rebuilt_hash}, not the recorded {}",
                    set.blob_hash
                ),
            ));
        }
        let parity = code.encode(&data_shards)?;
        let source_restored = !source_intact;

        if dry_run {
            return Ok(RepairReport {
                set_id: set.id.clone(),
                blob_hash: set.blob_hash.clone(),
                state: if lost == 0 {
                    set.parity_state()?
                } else {
                    ParityState::Degraded
                },
                dry_run: true,
                lost,
                rebuilt_shards: rebuilt,
                source_restored,
                bytes_written: 0,
            });
        }

        repo::set_state(self.pool(), &set.id, ParityState::Repairing, now_ms()).await?;

        let mut bytes_written = 0u64;
        if source_restored {
            let receipt = self
                .router
                .put(
                    Box::pin(io::Cursor::new(bytes.clone())),
                    SHARD_PLACEMENT,
                    Some(u64::try_from(bytes.len()).unwrap_or(0)),
                    Some(&set.blob_hash),
                )
                .await?;
            if receipt.blob_hash != set.blob_hash {
                repo::set_state(self.pool(), &set.id, ParityState::Failed, now_ms()).await?;
                return Err(ParityError::Inconsistent(
                    set.id.clone(),
                    "reconstructed source bytes changed on write".to_string(),
                ));
            }
            bytes_written = bytes_written.saturating_add(receipt.size_bytes);
        }

        for &index in &rebuilt {
            let shard_bytes = if index < code.data_shards() {
                &data_shards[index]
            } else {
                &parity[index - code.data_shards()]
            };
            let hash = self.write_shard(shard_bytes).await?;
            repo::insert_shard(
                self.pool(),
                &set.id,
                &NewParityShard {
                    id: new_id(),
                    shard_index: index,
                    is_parity: localwayback_core::db::DbBool(index >= code.data_shards()),
                    size: u64::try_from(shard_bytes.len()).unwrap_or(0),
                    blob_hash: hash,
                },
                now_ms(),
            )
            .await?;
            bytes_written =
                bytes_written.saturating_add(u64::try_from(shard_bytes.len()).unwrap_or(0));
        }

        repo::set_state(self.pool(), &set.id, ParityState::Ready, now_ms()).await?;
        self.audit(
            actor,
            "parity.repair",
            &set.id,
            serde_json::json!({
                "blob_hash": set.blob_hash.clone(),
                "lost": lost,
                "rebuilt_shards": rebuilt.len(),
                "source_restored": source_restored,
                "bytes_written": bytes_written,
            }),
        )
        .await?;
        info!(set = %set.id, lost, "parity set repaired");

        Ok(RepairReport {
            set_id: set.id.clone(),
            blob_hash: set.blob_hash.clone(),
            state: ParityState::Ready,
            dry_run: false,
            lost,
            rebuilt_shards: rebuilt,
            source_restored,
            bytes_written,
        })
    }

    // ----------------------------------------------------------------- delete

    /// Delete a parity set and release the shard blobs that nothing else
    /// references. The source blob and its replicas are never touched.
    pub async fn delete(&self, reference: &str, actor: &str) -> Result<DeleteReport> {
        self.ensure_enabled()?;
        let set = self.resolve_set(reference).await?;
        let released = self.release_set(&set).await?;

        self.audit(
            actor,
            "parity.delete",
            &set.id,
            serde_json::json!({
                "blob_hash": set.blob_hash.clone(),
                "released_blobs": released.len(),
            }),
        )
        .await?;
        Ok(DeleteReport {
            set_id: set.id,
            blob_hash: set.blob_hash,
            released_blobs: released,
        })
    }

    // ----------------------------------------------------------------- status

    pub async fn status(&self, limit: i64) -> Result<Vec<repo::ParitySetSummary>> {
        Ok(repo::list_with_counts(self.pool(), limit).await?)
    }

    // ---------------------------------------------------------------- helpers

    /// Accept a set id, a full blob hash, or a unique blob-hash prefix.
    async fn resolve_set(&self, reference: &str) -> Result<ParitySetRecord> {
        let reference = reference.trim();
        if reference.is_empty() {
            return Err(ParityError::Invalid(
                "a parity set id or blob hash is required".to_string(),
            ));
        }
        if let Some(set) = repo::get(self.pool(), reference).await? {
            return Ok(set);
        }
        let blob_hash = match self.resolve_blob_hash(reference).await {
            Ok(hash) => hash,
            // A non-hex reference is a set id that does not exist, not a
            // malformed blob hash.
            Err(ParityError::Invalid(_)) => {
                return Err(ParityError::NotFound(format!("parity set {reference}")));
            }
            Err(err) => return Err(err),
        };
        repo::for_blob(self.pool(), &blob_hash)
            .await?
            .ok_or_else(|| ParityError::NotFound(format!("parity set for blob {blob_hash}")))
    }

    async fn resolve_blob_hash(&self, reference: &str) -> Result<String> {
        let reference = reference.trim();
        if reference.is_empty() {
            return Err(ParityError::Invalid("a blob hash is required".to_string()));
        }
        if reference.len() == 64 && reference.chars().all(|c| c.is_ascii_hexdigit()) {
            let hash = reference.to_ascii_lowercase();
            blobs::get(self.pool(), &hash)
                .await?
                .ok_or_else(|| ParityError::NotFound(hash.clone()))?;
            return Ok(hash);
        }
        if !(4..=63).contains(&reference.len()) || !reference.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Err(ParityError::Invalid(
                "blob hash must be 4..64 hex characters".to_string(),
            ));
        }
        let rows = blobs::hashes_by_prefix(self.pool(), &reference.to_ascii_lowercase()).await?;
        match rows.len() {
            0 => Err(ParityError::NotFound(reference.to_string())),
            1 => Ok(rows.into_iter().next().unwrap_or_default()),
            _ => Err(ParityError::Invalid(
                "blob prefix is ambiguous; use more characters".to_string(),
            )),
        }
    }

    fn code_for(&self, set: &ParitySetRecord) -> Result<RsCode> {
        let data = usize::try_from(set.data_shards)
            .map_err(|_| ParityError::Inconsistent(set.id.clone(), "bad data_shards".into()))?;
        let parity = usize::try_from(set.parity_shards)
            .map_err(|_| ParityError::Inconsistent(set.id.clone(), "bad parity_shards".into()))?;
        Ok(RsCode::new(data, parity)?)
    }

    async fn load_slots(&self, set: &ParitySetRecord, code: &RsCode) -> Result<Vec<ShardSlot>> {
        let rows = repo::shards(self.pool(), &set.id).await?;
        if rows.len() != code.total_shards() {
            return Err(ParityError::Inconsistent(
                set.id.clone(),
                format!(
                    "{} shard row(s) recorded, expected {}",
                    rows.len(),
                    code.total_shards()
                ),
            ));
        }
        let mut slots = Vec::with_capacity(rows.len());
        for row in rows {
            slots.push(slot_from_row(set, code, row)?);
        }
        slots.sort_by_key(|slot| slot.index);
        for (position, slot) in slots.iter().enumerate() {
            if slot.index != position {
                return Err(ParityError::Inconsistent(
                    set.id.clone(),
                    format!("shard index {} is missing", position),
                ));
            }
        }

        let mut probed = Vec::with_capacity(slots.len());
        for mut slot in slots {
            self.probe_shard(&mut slot).await?;
            probed.push(slot);
        }
        Ok(probed)
    }

    /// Read one shard and record either its bytes or why it is unusable.
    async fn probe_shard(&self, slot: &mut ShardSlot) -> Result<()> {
        match self.router.get(&slot.expected_hash, None).await {
            Ok(mut reader) => {
                let mut bytes = Vec::new();
                let mut buffer = vec![0u8; READ_CHUNK];
                loop {
                    // A replica row can say "present" while the file has gone;
                    // the failure then shows up mid-read. That is a lost shard,
                    // not a server fault.
                    let read = match reader.read(&mut buffer).await {
                        Ok(read) => read,
                        Err(_) => {
                            slot.problem = Some("no readable replica".to_string());
                            return Ok(());
                        }
                    };
                    if read == 0 {
                        break;
                    }
                    if bytes.len().saturating_add(read) as u64 > slot.expected_size {
                        slot.problem = Some(format!(
                            "shard is longer than the recorded {} bytes",
                            slot.expected_size
                        ));
                        return Ok(());
                    }
                    bytes.extend_from_slice(&buffer[..read]);
                }
                if bytes.len() as u64 != slot.expected_size {
                    slot.problem = Some(format!(
                        "shard is {} bytes, recorded {}",
                        bytes.len(),
                        slot.expected_size
                    ));
                    return Ok(());
                }
                let hash = blake3::hash(&bytes).to_hex().to_string();
                if hash != slot.expected_hash {
                    slot.problem = Some("shard checksum does not match its address".to_string());
                    return Ok(());
                }
                slot.bytes = Some(bytes);
            }
            // Absent from every tier: a real loss, not a transient failure.
            Err(StorageError::NotFound(_))
            | Err(StorageError::NoReplica(_))
            | Err(StorageError::ReplicaMissing(_))
            | Err(StorageError::InvalidRange(_)) => {
                slot.problem = Some("no readable replica".to_string());
            }
            Err(err) => return Err(ParityError::Storage(err)),
        }
        Ok(())
    }

    /// When every data shard survives, recompute the parity shards and drop any
    /// that disagree. This catches a parity shard that is internally consistent
    /// but wrong for the current data.
    fn cross_check_parity(&self, code: &RsCode, slots: &mut [ShardSlot]) -> Result<()> {
        let data_ok = slots
            .iter()
            .take(code.data_shards())
            .all(|slot| slot.bytes.is_some());
        if !data_ok {
            return Ok(());
        }
        let data: Vec<Vec<u8>> = slots
            .iter()
            .take(code.data_shards())
            .filter_map(|slot| slot.bytes.clone())
            .collect();
        if data.len() != code.data_shards() {
            return Ok(());
        }
        let parity = code.encode(&data)?;
        for (row, expected) in parity.iter().enumerate() {
            let slot = &mut slots[code.data_shards() + row];
            if let Some(bytes) = &slot.bytes
                && bytes != expected
            {
                slot.bytes = None;
                slot.problem = Some("parity shard does not match the data shards".to_string());
            }
        }
        Ok(())
    }

    async fn read_verified_blob(&self, blob_hash: &str, expected_size: u64) -> Result<Vec<u8>> {
        let mut reader = match self.router.get(blob_hash, None).await {
            Ok(reader) => reader,
            Err(StorageError::ReplicaMissing(_)) => {
                return Err(ParityError::Inconsistent(
                    blob_hash.to_string(),
                    "source blob could not be read from any replica".to_string(),
                ));
            }
            Err(err) => return Err(err.into()),
        };
        let mut bytes = Vec::new();
        let mut buffer = vec![0u8; READ_CHUNK];
        loop {
            let read = match reader.read(&mut buffer).await {
                Ok(read) => read,
                Err(_) => {
                    return Err(ParityError::Inconsistent(
                        blob_hash.to_string(),
                        "source blob could not be read from any replica".to_string(),
                    ));
                }
            };
            if read == 0 {
                break;
            }
            if bytes.len().saturating_add(read) as u64 > expected_size {
                return Err(ParityError::Inconsistent(
                    blob_hash.to_string(),
                    "source blob is longer than its recorded size".to_string(),
                ));
            }
            bytes.extend_from_slice(&buffer[..read]);
        }
        if bytes.len() as u64 != expected_size {
            return Err(ParityError::Inconsistent(
                blob_hash.to_string(),
                format!(
                    "source blob is {} bytes, recorded {expected_size}",
                    bytes.len()
                ),
            ));
        }
        let hash = blake3::hash(&bytes).to_hex().to_string();
        if hash != blob_hash {
            return Err(ParityError::Inconsistent(
                blob_hash.to_string(),
                "source bytes do not hash to their address; run `blob verify` first".to_string(),
            ));
        }
        Ok(bytes)
    }

    async fn source_is_intact(&self, set: &ParitySetRecord) -> Result<bool> {
        let size = u64::try_from(set.total_bytes).unwrap_or(0);
        match self.read_verified_blob(&set.blob_hash, size).await {
            Ok(_) => Ok(true),
            Err(ParityError::Storage(StorageError::NotFound(_)))
            | Err(ParityError::Storage(StorageError::NoReplica(_)))
            | Err(ParityError::Storage(StorageError::ReplicaMissing(_)))
            | Err(ParityError::Inconsistent(_, _)) => Ok(false),
            Err(err) => Err(err),
        }
    }

    async fn write_shard(&self, bytes: &[u8]) -> Result<String> {
        let hash = blake3::hash(bytes).to_hex().to_string();
        let receipt = self
            .router
            .put(
                Box::pin(io::Cursor::new(bytes.to_vec())),
                SHARD_PLACEMENT,
                Some(u64::try_from(bytes.len()).unwrap_or(0)),
                Some(&hash),
            )
            .await?;
        if receipt.blob_hash != hash {
            return Err(ParityError::Inconsistent(
                hash,
                "shard content changed on write".to_string(),
            ));
        }
        Ok(receipt.blob_hash)
    }

    /// Delete a set's rows and release the shard blobs that nothing else
    /// references. Returns the released content hashes. The source blob is
    /// never released, even when (for a tiny blob) a shard shares its content.
    async fn release_set(&self, set: &ParitySetRecord) -> Result<Vec<String>> {
        let hashes = repo::delete(self.pool(), &set.id).await?;
        let mut released = Vec::new();
        for hash in hashes {
            if hash == set.blob_hash {
                continue;
            }
            if repo::hash_referenced_elsewhere(self.pool(), &hash, "").await? {
                continue;
            }
            self.release_blob(&hash).await?;
            released.push(hash);
        }
        Ok(released)
    }

    /// Delete every replica of an unreferenced shard blob, then drop its row.
    /// Failures are logged, never fatal: leaked bytes are better than lost data.
    async fn release_blob(&self, blob_hash: &str) -> Result<()> {
        if blobs::get(self.pool(), blob_hash).await?.is_none() {
            return Ok(());
        }
        for replica in replicas::list_for_blob(self.pool(), blob_hash).await? {
            if let Err(err) = self.router.delete_replica(blob_hash, &replica.tier).await {
                warn!(blob = %blob_hash, tier = %replica.tier, error = %err, "could not delete parity shard replica");
            }
        }
        if let Err(err) = blobs::delete_if_unreferenced(self.pool(), blob_hash).await {
            warn!(blob = %blob_hash, error = %err, "could not delete unreferenced shard row");
        }
        Ok(())
    }

    async fn audit(
        &self,
        actor: &str,
        action: &str,
        set_id: &str,
        detail: serde_json::Value,
    ) -> Result<()> {
        audit::append(
            self.pool(),
            actor,
            action,
            Some("parity_set"),
            Some(set_id),
            Some(&detail.to_string()),
            None,
        )
        .await?;
        Ok(())
    }
}

fn slot_from_row(
    set: &ParitySetRecord,
    code: &RsCode,
    row: ParityShardRecord,
) -> Result<ShardSlot> {
    let index = usize::try_from(row.shard_index).map_err(|_| {
        ParityError::Inconsistent(set.id.clone(), "shard index is negative".to_string())
    })?;
    if index >= code.total_shards() {
        return Err(ParityError::Inconsistent(
            set.id.clone(),
            format!("shard index {index} is out of range"),
        ));
    }
    let is_parity = index >= code.data_shards();
    if *row.is_parity != is_parity {
        return Err(ParityError::Inconsistent(
            set.id.clone(),
            format!("shard {index} has the wrong parity flag"),
        ));
    }
    Ok(ShardSlot {
        index,
        is_parity,
        expected_hash: row.blob_hash,
        expected_size: u64::try_from(row.size).unwrap_or(0),
        bytes: None,
        problem: None,
    })
}

fn shard_status(slot: &ShardSlot) -> ShardStatus {
    ShardStatus {
        index: slot.index,
        is_parity: slot.is_parity,
        blob_hash: slot.expected_hash.clone(),
        size: slot.expected_size,
        present: slot.bytes.is_some(),
        problem: slot.problem.clone(),
    }
}

fn state_for(lost: usize, parity: usize) -> ParityState {
    if lost == 0 {
        ParityState::Ready
    } else if lost <= parity {
        ParityState::Degraded
    } else {
        ParityState::Failed
    }
}

fn usize_from(value: u64) -> Result<usize> {
    usize::try_from(value)
        .map_err(|_| ParityError::Invalid(format!("size {value} does not fit in memory")))
}

impl From<crate::rs::RsError> for ParityError {
    fn from(err: crate::rs::RsError) -> Self {
        match err {
            crate::rs::RsError::NotEnoughShards { have, need } => {
                Self::InsufficientShards { have, need }
            }
            other => Self::Invalid(other.to_string()),
        }
    }
}
