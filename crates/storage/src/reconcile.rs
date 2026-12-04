//! DB vs. storage reconciliation for `localwayback doctor --fix`.
//!
//! Reads are never destructive. With `fix`, missing replicas are marked
//! `missing`, unknown-but-valid files are adopted (blob + replica + item), and
//! files whose content does not match their content-addressed path are moved to
//! quarantine.

use std::collections::HashMap;

use futures::StreamExt;
use localwayback_core::domain::{Origin, ReplicaState};
use localwayback_core::ids::now_ms;
use localwayback_core::repos::blobs::NewBlob;
use localwayback_core::repos::items::NewItem;
use localwayback_core::repos::{audit, blobs, items, quarantine, replicas};
use sqlx::SqlitePool;
use tracing::warn;

use crate::error::{Result, StorageError};
use crate::integrity;
use crate::router::{StorageRouter, trash_date};

#[derive(Debug, Clone, Default)]
pub struct ReconcileReport {
    pub tier: String,
    pub fix: bool,
    pub db_replicas: u64,
    pub storage_files: u64,
    pub missing_in_storage: u64,
    pub adopted: u64,
    pub mismatched: u64,
    pub orphans: u64,
    pub quarantined: u64,
    pub still_missing: u64,
    pub errors: u64,
}

pub async fn reconcile_tier(
    pool: &SqlitePool,
    router: &StorageRouter,
    tier: &str,
    fix: bool,
) -> Result<ReconcileReport> {
    let runtime = router.tier(tier)?;
    let mut report = ReconcileReport {
        tier: tier.to_string(),
        fix,
        ..ReconcileReport::default()
    };

    let db_replicas = replicas::list_for_tier(pool, tier, None).await?;
    report.db_replicas = db_replicas.len() as u64;
    let by_key: HashMap<String, _> = db_replicas
        .iter()
        .map(|replica| (replica.backend_key.clone(), replica.clone()))
        .collect();

    let mut files: HashMap<String, u64> = HashMap::new();
    let mut stream = runtime.backend.list("blobs/").await?;
    while let Some(item) = stream.next().await {
        match item {
            Ok(meta) => {
                files.insert(meta.key, meta.size);
            }
            Err(err) => {
                warn!(tier, error = %err, "reconcile listing failed");
                report.errors += 1;
            }
        }
    }
    report.storage_files = files.len() as u64;

    for replica in &db_replicas {
        if !matches!(replica.state.as_str(), "present" | "verifying") {
            continue;
        }
        if let Some(actual_size) = files.get(&replica.backend_key) {
            if let Some(expected) = replica.bytes_on_disk
                && *actual_size != u64::try_from(expected).unwrap_or(u64::MAX)
            {
                report.mismatched += 1;
                if fix {
                    replicas::set_state(
                        pool,
                        &replica.blob_hash,
                        tier,
                        ReplicaState::Corrupt,
                        Some("size mismatch during doctor reconciliation"),
                        now_ms(),
                    )
                    .await?;
                    audit::append(
                        pool,
                        "doctor",
                        "doctor.mismatch",
                        Some("blob"),
                        Some(&replica.blob_hash),
                        Some(&format!(
                            "{{\"tier\":\"{tier}\",\"key\":\"{}\",\"expected\":{expected},\"actual\":{actual_size}}}",
                            replica.backend_key
                        )),
                        None,
                    )
                    .await?;
                }
            }
            continue;
        }
        report.missing_in_storage += 1;
        if fix {
            replicas::set_state(
                pool,
                &replica.blob_hash,
                tier,
                ReplicaState::Missing,
                Some("file missing during doctor reconciliation"),
                now_ms(),
            )
            .await?;
            audit::append(
                pool,
                "doctor",
                "replica.missing",
                Some("blob"),
                Some(&replica.blob_hash),
                Some(&format!(
                    "{{\"tier\":\"{tier}\",\"key\":\"{}\"}}",
                    replica.backend_key
                )),
                None,
            )
            .await?;
            report.still_missing += 1;
        }
    }

    let orphans: Vec<String> = files
        .into_keys()
        .filter(|key| !by_key.contains_key(key))
        .collect();

    for key in orphans {
        report.orphans += 1;
        if !fix {
            continue;
        }

        let basename = key.rsplit('/').next().unwrap_or_default();
        let expected = basename.to_ascii_lowercase();
        let reader = match runtime.backend.get_stream(&key, None).await {
            Ok(reader) => reader,
            Err(err) => {
                quarantine_object(pool, router, tier, &key, &format!("unreadable: {err}"), 0)
                    .await?;
                report.quarantined += 1;
                continue;
            }
        };
        let digests = match integrity::hash_reader(reader).await {
            Ok(digests) => digests,
            Err(err) => {
                quarantine_object(pool, router, tier, &key, &format!("unreadable: {err}"), 0)
                    .await?;
                report.quarantined += 1;
                continue;
            }
        };

        if digests.blake3_hex != expected {
            quarantine_object(
                pool,
                router,
                tier,
                &key,
                "content hash does not match path",
                digests.bytes,
            )
            .await?;
            report.quarantined += 1;
            continue;
        }

        blobs::upsert(
            pool,
            &NewBlob {
                blake3_hex: digests.blake3_hex.clone(),
                sha256_hex: digests.sha256_hex.clone(),
                size_bytes: digests.bytes,
                mime: None,
                media_kind: "other".to_string(),
                format_id: None,
            },
            now_ms(),
        )
        .await?;
        replicas::upsert_present(
            pool,
            &digests.blake3_hex,
            tier,
            &key,
            digests.bytes,
            now_ms(),
        )
        .await?;

        if items::find_by_blob(pool, &digests.blake3_hex)
            .await?
            .is_empty()
        {
            let item = NewItem {
                primary_blob_hash: Some(digests.blake3_hex.clone()),
                size_bytes: i64::try_from(digests.bytes).ok(),
                media_kind: Some("other".to_string()),
                source_path: Some(key.clone()),
                provenance_json: Some(format!(
                    "{{\"adopted_by\":\"doctor\",\"storage_key\":\"{key}\",\"tier\":\"{tier}\"}}"
                )),
                ..NewItem::new(
                    format!("Adopted {basename}"),
                    "manual",
                    Origin::Manual.as_str(),
                )
            };
            items::insert(pool, &item).await?;
        }

        audit::append(
            pool,
            "doctor",
            "doctor.adopt",
            Some("blob"),
            Some(&digests.blake3_hex),
            Some(&format!(
                "{{\"tier\":\"{tier}\",\"key\":\"{key}\",\"bytes\":{}}}",
                digests.bytes
            )),
            None,
        )
        .await?;
        report.adopted += 1;
    }

    Ok(report)
}

async fn quarantine_object(
    pool: &SqlitePool,
    router: &StorageRouter,
    tier: &str,
    key: &str,
    reason: &str,
    size_bytes: u64,
) -> Result<()> {
    let runtime = router.tier(tier)?;
    let basename = key.rsplit('/').next().unwrap_or("object");
    let quarantine_key = format!("quarantine/{}/{tier}/{basename}", trash_date(now_ms()));
    runtime
        .backend
        .move_object(key, &quarantine_key)
        .await
        .map_err(|err| StorageError::backend(tier, format!("quarantine move: {err}")))?;
    quarantine::insert(
        pool,
        tier,
        key,
        &quarantine_key,
        reason,
        Some(size_bytes),
        now_ms(),
    )
    .await?;
    audit::append(
        pool,
        "doctor",
        "doctor.quarantine",
        Some("storage_key"),
        Some(key),
        Some(&format!(
            "{{\"tier\":\"{tier}\",\"quarantine_key\":\"{quarantine_key}\",\"reason\":\"{}\"}}",
            reason.replace('"', "'")
        )),
        None,
    )
    .await?;
    Ok(())
}
