//! IA item ingest, CDX capture import and WARC indexing.

use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use localwayback_core::domain::Origin;
use localwayback_core::ids::now_ms;
use localwayback_core::repos::{collections, items, quarantine, tags};
use localwayback_ingest::{IngestRequest, IngestService};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha1::Digest as _;
use sqlx::AnyPool;
use tracing::{info, warn};

use crate::checksums::{self, FileDigests};
use crate::client::{CdxQuery, IaClient};
use crate::error::{IaError, Result};
use crate::model::{self, FileFilter, IaMetadata};
use crate::repo::{self, NewCapture};
use crate::warc;

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ItemRequest {
    pub identifier: String,
    #[serde(default)]
    pub file_globs: Vec<String>,
    #[serde(default)]
    pub collection: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileOutcome {
    pub filename: String,
    pub status: String,
    pub item_id: Option<String>,
    pub blob_hash: Option<String>,
    pub size_bytes: u64,
    pub verification: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ItemReport {
    pub identifier: String,
    pub metadata_item_id: Option<String>,
    pub files: Vec<FileOutcome>,
    pub downloaded: usize,
    pub skipped: usize,
    pub verified: usize,
    pub quarantined: usize,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct CdxRequest {
    pub url_pattern: String,
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub match_type: Option<String>,
    #[serde(default)]
    pub collapse: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
    /// Rows already consumed; also the pagination cursor persisted in a job.
    #[serde(default)]
    pub offset: u64,
    #[serde(default)]
    pub max_captures: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CdxReport {
    pub rows: usize,
    pub inserted: usize,
    pub payloads: usize,
    pub missing_payloads: usize,
    pub rejected: usize,
    pub next_offset: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WarcReport {
    pub filename: String,
    pub item_id: String,
    pub records: usize,
    pub responses: usize,
}

/// High-level IA operations used by jobs, CLI and the UI.
pub struct IaService {
    client: Arc<IaClient>,
    ingest: Arc<IngestService>,
    pool: AnyPool,
    download_dir: PathBuf,
    previews_enabled: AtomicBool,
}

impl IaService {
    pub fn new(
        client: Arc<IaClient>,
        ingest: Arc<IngestService>,
        download_dir: PathBuf,
    ) -> Result<Arc<Self>> {
        std::fs::create_dir_all(&download_dir)?;
        let pool = ingest.pool().clone();
        Ok(Arc::new(Self {
            client,
            ingest,
            pool,
            download_dir,
            previews_enabled: AtomicBool::new(false),
        }))
    }

    /// Whether the process has the preview engine (and capture_thumb handler)
    /// enabled. Capture ingest only queues thumbnail jobs when this is true.
    pub fn set_previews_enabled(&self, enabled: bool) {
        self.previews_enabled.store(enabled, Ordering::Relaxed);
    }

    fn previews_enabled(&self) -> bool {
        self.previews_enabled.load(Ordering::Relaxed)
    }

    async fn queue_capture_thumb(&self, capture_id: &str, mime: Option<&str>) {
        crate::capture_thumb::maybe_enqueue_capture_thumb(
            self.ingest.router().enqueuer().map(|e| e.as_ref()),
            capture_id,
            mime,
            self.previews_enabled(),
        )
        .await;
    }

    async fn requeue_host_pages(&self, url_key_prefix: &str, checked_before_ms: i64) {
        let enqueuer = self.ingest.router().enqueuer().map(|e| e.as_ref());
        if let Err(err) = crate::capture_thumb::requeue_html_captures_for_host_prefix(
            &self.pool,
            enqueuer,
            url_key_prefix,
            self.previews_enabled(),
            checked_before_ms,
            16,
        )
        .await
        {
            warn!(
                url_key_prefix,
                error = %err,
                "could not requeue capture thumbnails for host"
            );
        }
    }

    /// Build a service against the live Internet Archive using the ingest
    /// service's data directory for temporary downloads.
    pub fn from_ingest(ingest: Arc<IngestService>) -> Result<Arc<Self>> {
        let base = ingest
            .temp_dir()
            .parent()
            .map(|parent| parent.join("ia"))
            .unwrap_or_else(|| std::env::temp_dir().join("localwayback-ia"));
        Self::new(Arc::new(IaClient::with_defaults()), ingest, base)
    }

    pub fn client(&self) -> &IaClient {
        &self.client
    }

    pub fn pool(&self) -> &AnyPool {
        &self.pool
    }

    /// Metadata-only dry run: no downloads, no database writes.
    pub async fn plan(&self, request: &ItemRequest) -> Result<model::IaPlan> {
        let metadata = self.client.metadata(&request.identifier).await?;
        let filter = FileFilter::from_args(&request.file_globs);
        Ok(model::plan(&request.identifier, &metadata, &filter))
    }

    pub async fn ingest_item(&self, request: &ItemRequest) -> Result<ItemReport> {
        let raw = self.client.metadata_raw(&request.identifier).await?;
        let metadata: IaMetadata = serde_json::from_slice(&raw)?;
        let filter = FileFilter::from_args(&request.file_globs);
        let plan = model::plan(&request.identifier, &metadata, &filter);
        if plan.files.is_empty() {
            return Err(IaError::NoFilesSelected {
                identifier: request.identifier.clone(),
            });
        }
        let collection_id = self
            .resolve_collection(request.collection.as_deref())
            .await?;
        let fetched_at = now_ms();

        let metadata_item_id = self
            .store_metadata(
                &request.identifier,
                &raw,
                &metadata,
                collection_id.as_deref(),
                &request.tags,
                fetched_at,
            )
            .await?;

        let mut report = ItemReport {
            identifier: request.identifier.clone(),
            metadata_item_id: metadata_item_id.clone(),
            files: Vec::new(),
            downloaded: 0,
            skipped: 0,
            verified: 0,
            quarantined: 0,
        };

        for planned in &plan.files {
            let Some(file) = metadata
                .files
                .iter()
                .find(|file| file.name == planned.name)
                .cloned()
            else {
                continue;
            };
            let checksum = file.dedupe_checksum();
            if repo::ia_file_get(&self.pool, &request.identifier, &file.name, &checksum)
                .await?
                .is_some()
            {
                report.skipped += 1;
                report.files.push(FileOutcome {
                    filename: file.name.clone(),
                    status: "already_present".to_string(),
                    item_id: None,
                    blob_hash: None,
                    size_bytes: file.size.unwrap_or(0),
                    verification: "not_checked".to_string(),
                    error: None,
                });
                continue;
            }

            let outcome = self
                .ingest_one_file(
                    request,
                    &metadata,
                    &file,
                    collection_id.as_deref(),
                    &checksum,
                    fetched_at,
                )
                .await;
            match outcome {
                Ok(result) => {
                    report.downloaded += 1;
                    if result.verification == "verified" {
                        report.verified += 1;
                    }
                    if result.status == "quarantined" {
                        report.quarantined += 1;
                    }
                    report.files.push(result);
                }
                Err(err) => {
                    warn!(
                        identifier = %request.identifier,
                        filename = %file.name,
                        error = %err,
                        "IA file ingest failed"
                    );
                    let _ = repo::ia_file_upsert(
                        &self.pool,
                        &request.identifier,
                        &file.name,
                        &checksum,
                        None,
                        "failed",
                        file.size.unwrap_or(0),
                        Some(&err.to_string()),
                    )
                    .await;
                    report.files.push(FileOutcome {
                        filename: file.name.clone(),
                        status: "failed".to_string(),
                        item_id: None,
                        blob_hash: None,
                        size_bytes: file.size.unwrap_or(0),
                        verification: "not_checked".to_string(),
                        error: Some(err.to_string()),
                    });
                }
            }
        }

        Ok(report)
    }

    async fn store_metadata(
        &self,
        identifier: &str,
        raw: &[u8],
        metadata: &IaMetadata,
        collection_id: Option<&str>,
        caller_tags: &[String],
        fetched_at: i64,
    ) -> Result<Option<String>> {
        use sha2::Digest as _;
        let checksum = format!("sha256:{}", hex::encode(sha2::Sha256::digest(raw)));
        let filename = format!("{identifier}.metadata.json");
        if repo::ia_file_get(&self.pool, identifier, &filename, &checksum)
            .await?
            .is_some()
        {
            let existing: Option<String> = localwayback_core::db::query_scalar(
                "SELECT item_id FROM ia_item_files
                 WHERE identifier = ? AND filename = ? AND checksum = ?",
            )
            .bind(identifier)
            .bind(&filename)
            .bind(&checksum)
            .fetch_one(&self.pool)
            .await?;
            if existing.is_some() {
                return Ok(existing);
            }
        }
        let mapping = model::map_item(metadata, identifier, "metadata.json");
        let mut tags = mapping.tags;
        tags.extend(caller_tags.iter().cloned());
        tags.sort();
        tags.dedup();
        let provenance = self.provenance(identifier, metadata, None, fetched_at, &[]);
        let request = IngestRequest {
            filename: filename.clone(),
            claimed_mime: Some("application/json".to_string()),
            title: Some(format!("IA metadata · {identifier}")),
            collection_id: collection_id.map(str::to_string),
            tags,
            origin: Origin::IaItem.as_str().to_string(),
            source_type: "ia_item".to_string(),
            source_ref: Some(identifier.to_string()),
            source_path: Some(filename.clone()),
            placement_key: None,
            size_hint: Some(raw.len() as u64),
            pinned: false,
            actor: "ia".to_string(),
            provenance_json: Some(provenance),
        };
        let outcome = self
            .ingest
            .ingest_stream(Box::pin(Cursor::new(raw.to_vec())), request)
            .await?;
        items::set_origin_verified(&self.pool, &outcome.item_id, "not_checked").await?;
        repo::ia_file_upsert(
            &self.pool,
            identifier,
            &filename,
            &checksum,
            Some(&outcome.item_id),
            "ok",
            raw.len() as u64,
            None,
        )
        .await?;
        Ok(Some(outcome.item_id))
    }

    async fn ingest_one_file(
        &self,
        request: &ItemRequest,
        metadata: &IaMetadata,
        file: &crate::model::IaFile,
        collection_id: Option<&str>,
        checksum: &str,
        fetched_at: i64,
    ) -> Result<FileOutcome> {
        let dest = self.download_dir.join(format!(
            "{}-{}",
            localwayback_core::ids::new_id(),
            safe_filename(&file.name)
        ));
        let url = self.download_url(&request.identifier, &file.name);
        let download = self.client.download(&url, &dest).await?;
        let digests = checksums::digest_file(&dest).await?;
        let verification = checksums::verify(
            file.md5.as_deref(),
            file.sha1.as_deref(),
            file.crc32.as_deref(),
            &digests,
        );
        let mapping = model::map_item(metadata, &request.identifier, &file.name);
        let mut tags = mapping.tags;
        tags.extend(request.tags.iter().cloned());
        tags.sort();
        tags.dedup();
        let provenance =
            self.provenance(&request.identifier, metadata, Some(file), fetched_at, &[]);
        let ingest_request = IngestRequest {
            filename: file.name.clone(),
            claimed_mime: None,
            title: Some(mapping.title),
            collection_id: collection_id.map(str::to_string),
            tags,
            origin: Origin::IaItem.as_str().to_string(),
            source_type: "ia_item".to_string(),
            source_ref: Some(request.identifier.clone()),
            source_path: Some(file.name.clone()),
            placement_key: None,
            size_hint: Some(digests.size),
            pinned: false,
            actor: "ia".to_string(),
            provenance_json: Some(provenance),
        };
        let outcome = self.ingest.ingest_path(&dest, ingest_request).await?;
        if let Some(description) = mapping.description {
            localwayback_core::db::query(
                "UPDATE items SET description = ?, updated_at = ? WHERE id = ?",
            )
            .bind(description)
            .bind(now_ms())
            .bind(&outcome.item_id)
            .execute(&self.pool)
            .await?;
        }

        for verdict in &verification.verdicts {
            items::upsert_origin_check(
                &self.pool,
                &outcome.item_id,
                verdict.algorithm,
                Some(&verdict.expected),
                Some(&verdict.actual),
                if verdict.matched {
                    "verified"
                } else {
                    "mismatch"
                },
                Some(&url),
            )
            .await?;
        }
        items::set_origin_verified(&self.pool, &outcome.item_id, verification.state).await?;

        let mut status = "ok";
        let mut error = None;
        if verification.mismatch() {
            status = "quarantined";
            error = Some("checksum mismatch".to_string());
            quarantine::insert(
                &self.pool,
                "ia",
                &dest.to_string_lossy(),
                &dest.to_string_lossy(),
                &format!(
                    "IA checksum mismatch for {}/{} ({})",
                    request.identifier, file.name, verification.state
                ),
                Some(digests.size),
                now_ms(),
            )
            .await?;
            repo::alert(
                &self.pool,
                "ia_checksum_mismatch",
                &format!(
                    "IA file {}/{} did not match the published checksum",
                    request.identifier, file.name
                ),
                json!({
                    "identifier": request.identifier,
                    "filename": file.name,
                    "item_id": outcome.item_id,
                    "checksums": verification.verdicts.iter().map(|verdict| json!({
                        "algorithm": verdict.algorithm,
                        "expected": verdict.expected,
                        "actual": verdict.actual,
                    })).collect::<Vec<_>>(),
                }),
            )
            .await?;
            let quarantined = self.download_dir.join("quarantine");
            std::fs::create_dir_all(&quarantined)?;
            let target = quarantined.join(dest.file_name().unwrap_or_default());
            if let Err(err) = std::fs::rename(&dest, &target) {
                warn!(error = %err, "could not move a mismatched IA file to quarantine");
            }
        } else {
            let _ = tokio::fs::remove_file(&dest).await;
        }

        repo::ia_file_upsert(
            &self.pool,
            &request.identifier,
            &file.name,
            checksum,
            Some(&outcome.item_id),
            status,
            digests.size,
            error.as_deref(),
        )
        .await?;

        if download.attempts > 1 || download.resumed {
            info!(
                identifier = %request.identifier,
                filename = %file.name,
                attempts = download.attempts,
                resumed = download.resumed,
                "IA download completed after a retry"
            );
        }

        Ok(FileOutcome {
            filename: file.name.clone(),
            status: status.to_string(),
            item_id: Some(outcome.item_id),
            blob_hash: Some(outcome.blob_hash),
            size_bytes: digests.size,
            verification: verification.state.to_string(),
            error,
        })
    }

    fn provenance(
        &self,
        identifier: &str,
        metadata: &IaMetadata,
        file: Option<&crate::model::IaFile>,
        fetched_at: i64,
        extra: &[String],
    ) -> String {
        json!({
            "ia": {
                "identifier": identifier,
                "server": metadata.server,
                "dir": metadata.dir,
                "fetched_at": fetched_at,
                "metadata_updated": metadata.item_last_updated,
                "files": file.map(|file| json!({
                    "name": file.name,
                    "source": file.source,
                    "size": file.size,
                    "md5": file.md5,
                    "sha1": file.sha1,
                    "crc32": file.crc32,
                    "format": file.format,
                })).into_iter().collect::<Vec<_>>(),
                "extra": extra,
            }
        })
        .to_string()
    }

    fn download_url(&self, identifier: &str, filename: &str) -> String {
        let encoded: Vec<String> = filename
            .split('/')
            .map(|part| url::form_urlencoded::byte_serialize(part.as_bytes()).collect::<String>())
            .collect();
        format!(
            "{}/download/{}/{}",
            self.client.archive_base().trim_end_matches('/'),
            url::form_urlencoded::byte_serialize(identifier.as_bytes()).collect::<String>(),
            encoded.join("/")
        )
    }

    async fn resolve_collection(&self, value: Option<&str>) -> Result<Option<String>> {
        let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
            return Ok(None);
        };
        if let Some(collection) = collections::get_by_slug(&self.pool, value).await? {
            return Ok(Some(collection.id));
        }
        if let Some(collection) = collections::get(&self.pool, value).await? {
            return Ok(Some(collection.id));
        }
        Err(IaError::Core(localwayback_core::CoreError::NotFound(
            format!("collection {value}"),
        )))
    }

    /// Import a CDX query page by page, one capture per row.
    pub async fn ingest_cdx(&self, request: &CdxRequest) -> Result<CdxReport> {
        let page_size = request.limit.unwrap_or(100).clamp(1, 500);
        let max_captures = request.max_captures.unwrap_or(u64::MAX);
        let mut report = CdxReport {
            rows: 0,
            inserted: 0,
            payloads: 0,
            missing_payloads: 0,
            rejected: 0,
            next_offset: None,
        };
        let mut offset = request.offset;
        let start = offset;
        // Debounce host requeues once per import job, keyed by host url_key
        // prefix, with the latest image capture insertion time for that host.
        let mut image_hosts: HashMap<String, i64> = HashMap::new();
        while (offset - start) < max_captures {
            let query = CdxQuery {
                url_pattern: request.url_pattern.clone(),
                from: request.from.clone(),
                to: request.to.clone(),
                match_type: request.match_type.clone(),
                collapse: request.collapse.clone(),
                limit: Some(page_size),
                offset,
            };
            let rows = self.client.cdx(&query).await?;
            if rows.is_empty() {
                break;
            }
            let fetched = rows.len() as u64;
            for row in &rows {
                report.rows += 1;
                match self.ingest_cdx_row(row).await {
                    Ok(outcome) => {
                        if outcome.inserted {
                            report.inserted += 1;
                        }
                        if outcome.payload {
                            report.payloads += 1;
                            if crate::capture_thumb::is_image_mime(Some(row.mimetype.as_str()))
                                && let Some(prefix) =
                                    crate::capture_thumb::host_url_key_prefix(&row.original)
                            {
                                let seen_at = now_ms();
                                image_hosts
                                    .entry(prefix)
                                    .and_modify(|at| *at = (*at).max(seen_at))
                                    .or_insert(seen_at);
                            }
                        } else {
                            report.missing_payloads += 1;
                        }
                    }
                    Err(IaError::PrivateTarget(target)) => {
                        report.rejected += 1;
                        warn!(url = %row.original, target, "rejected a private CDX target");
                    }
                    Err(err) => {
                        report.missing_payloads += 1;
                        warn!(url = %row.original, error = %err, "CDX capture failed");
                    }
                }
                offset += 1;
            }
            if fetched < page_size as u64 {
                break;
            }
            report.next_offset = Some(offset);
        }
        for (prefix, checked_before) in image_hosts {
            self.requeue_host_pages(&prefix, checked_before).await;
        }
        Ok(report)
    }

    async fn ingest_cdx_row(&self, row: &crate::client::CdxRow) -> Result<CdxOutcome> {
        if row.original.trim().is_empty() || row.timestamp.len() != 14 {
            return Err(IaError::InvalidUrl(format!(
                "bad CDX row: {:?}",
                row.original
            )));
        }
        let captured_at = crate::canonical::timestamp_14_to_ms(&row.timestamp);
        let mut capture = NewCapture::new(
            row.original.clone(),
            row.timestamp.clone(),
            "ia_cdx",
            Origin::IaWayback.as_str(),
        );
        capture.captured_at = captured_at;
        capture.status = row.status().map(i64::from);
        capture.mime = non_empty(&row.mimetype);
        capture.digest = non_empty(&row.digest);
        capture.source_ref = Some(format!("cdx:{}", row.digest));
        capture.provenance_json = Some(
            json!({
                "cdx": {
                    "timestamp": row.timestamp,
                    "url": row.original,
                    "status": row.statuscode,
                    "mime": row.mimetype,
                    "digest": row.digest,
                    "length": row.length,
                }
            })
            .to_string(),
        );
        let (id, inserted) = repo::insert_capture(&self.pool, &capture).await?;
        if !inserted {
            let existing = repo::get(&self.pool, &id).await?;
            if existing.as_ref().is_some_and(|row| *row.payload_present) {
                return Ok(CdxOutcome {
                    inserted,
                    payload: true,
                });
            }
        }

        let status = row.status();
        if status.is_some_and(|status| !(200..400).contains(&status)) {
            return Ok(CdxOutcome {
                inserted,
                payload: false,
            });
        }

        let dest = self
            .download_dir
            .join(format!("{}-capture.bin", localwayback_core::ids::new_id()));
        match self
            .client
            .fetch_capture(&row.timestamp, &row.original, &dest)
            .await
        {
            Ok(_) => {
                let checksum = checksums::digest_file(&dest).await?;
                let filename = capture_filename(&row.original, &row.timestamp);
                let request = IngestRequest {
                    filename,
                    claimed_mime: None,
                    title: Some(row.original.clone()),
                    collection_id: None,
                    tags: vec!["source:ia-wayback".to_string()],
                    origin: Origin::IaWayback.as_str().to_string(),
                    source_type: "ia_wayback".to_string(),
                    source_ref: Some(format!(
                        "web.archive.org/web/{}/{}",
                        row.timestamp, row.original
                    )),
                    source_path: None,
                    placement_key: None,
                    size_hint: Some(checksum.size),
                    pinned: false,
                    actor: "ia".to_string(),
                    provenance_json: capture.provenance_json.clone(),
                };
                let outcome = self.ingest.ingest_path(&dest, request).await?;
                repo::set_payload(
                    &self.pool,
                    &id,
                    &outcome.blob_hash,
                    checksum.size,
                    row.mimetype.as_str().into(),
                )
                .await?;
                self.queue_capture_thumb(&id, Some(row.mimetype.as_str()))
                    .await;
                let _ = tokio::fs::remove_file(&dest).await;
                Ok(CdxOutcome {
                    inserted,
                    payload: true,
                })
            }
            Err(err @ IaError::PrivateTarget(_)) => {
                repo::mark_payload_missing(&self.pool, &id, &err.to_string()).await?;
                Err(err)
            }
            Err(err) => {
                repo::mark_payload_missing(&self.pool, &id, &err.to_string()).await?;
                Ok(CdxOutcome {
                    inserted,
                    payload: false,
                })
            }
        }
    }

    /// Store a WARC file and index its response records.
    pub async fn import_warc(
        &self,
        path: &Path,
        filename: &str,
        collection: Option<&str>,
        tags: &[String],
    ) -> Result<WarcReport> {
        let digests = checksums::digest_file(path).await?;
        let collection_id = self.resolve_collection(collection).await?;
        let (item_id, blob_hash) =
            match repo::warc_import_get(&self.pool, filename, &digests.sha256).await? {
                Some(existing) if existing.item_id.is_some() => (
                    existing.item_id.unwrap_or_default(),
                    existing.blob_hash.unwrap_or_default(),
                ),
                _ => {
                    let mut mapped = vec!["source:warc".to_string()];
                    mapped.extend(tags.iter().cloned());
                    let request = IngestRequest {
                        filename: filename.to_string(),
                        claimed_mime: None,
                        title: Some(format!("WARC import · {filename}")),
                        collection_id,
                        tags: mapped,
                        origin: Origin::WarcImport.as_str().to_string(),
                        source_type: "warc_import".to_string(),
                        source_ref: Some(filename.to_string()),
                        source_path: Some(path.to_string_lossy().to_string()),
                        placement_key: None,
                        size_hint: Some(digests.size),
                        pinned: false,
                        actor: "warc".to_string(),
                        provenance_json: Some(
                            json!({
                                "warc": {
                                    "filename": filename,
                                    "sha256": digests.sha256,
                                    "bytes": digests.size,
                                }
                            })
                            .to_string(),
                        ),
                    };
                    let outcome = self.ingest.ingest_path(path, request).await?;
                    (outcome.item_id, outcome.blob_hash)
                }
            };

        let (records, responses) = self
            .index_warc_records(path, filename, &item_id, &blob_hash)
            .await?;

        repo::warc_import_upsert(
            &self.pool,
            filename,
            &digests.sha256,
            &blob_hash,
            &item_id,
            records as i64,
            responses as i64,
        )
        .await?;

        Ok(WarcReport {
            filename: filename.to_string(),
            item_id,
            records,
            responses,
        })
    }

    /// Index a WARC whose bytes were already stored as an item's primary blob
    /// (for example through the chunked upload API).
    pub async fn index_warc_for_item(
        &self,
        path: &Path,
        filename: &str,
        item_id: &str,
        blob_hash: &str,
    ) -> Result<WarcReport> {
        let digests = checksums::digest_file(path).await?;
        tags::tag_item(&self.pool, item_id, "source:warc").await?;
        let (records, responses) = self
            .index_warc_records(path, filename, item_id, blob_hash)
            .await?;
        repo::warc_import_upsert(
            &self.pool,
            filename,
            &digests.sha256,
            blob_hash,
            item_id,
            records as i64,
            responses as i64,
        )
        .await?;
        Ok(WarcReport {
            filename: filename.to_string(),
            item_id: item_id.to_string(),
            records,
            responses,
        })
    }

    /// Materialize a stored WARC blob and index its response records against
    /// the item that owns it. Used by the chunked-upload job and any caller
    /// that already has a deduplicated blob.
    pub async fn index_warc_blob(
        &self,
        blob_hash: &str,
        filename: &str,
        item_id: &str,
    ) -> Result<WarcReport> {
        let directory = self
            .ingest
            .temp_dir()
            .parent()
            .map(|parent| parent.join("warc"))
            .unwrap_or_else(|| self.ingest.temp_dir().join("warc"));
        tokio::fs::create_dir_all(&directory).await?;
        let path = directory.join(format!("{}.part", localwayback_core::ids::new_id()));
        let result = async {
            let mut reader = self.ingest.router().get(blob_hash, None).await?;
            let mut file = tokio::fs::File::create(&path).await?;
            tokio::io::copy(&mut reader, &mut file).await?;
            tokio::io::AsyncWriteExt::flush(&mut file).await?;
            warc::validate_file(&path, filename).map_err(IaError::Warc)?;
            self.index_warc_for_item(&path, filename, item_id, blob_hash)
                .await
        }
        .await;
        let _ = tokio::fs::remove_file(&path).await;
        result
    }

    async fn index_warc_records(
        &self,
        path: &Path,
        filename: &str,
        item_id: &str,
        blob_hash: &str,
    ) -> Result<(usize, usize)> {
        let path = path.to_path_buf();
        let filename = filename.to_string();
        let item_id = item_id.to_string();
        let blob_hash = blob_hash.to_string();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<NewCapture>>(2);
        let producer_filename = filename.clone();
        let producer = tokio::task::spawn_blocking(move || {
            parse_warc_batches(&path, &producer_filename, &item_id, &blob_hash, tx)
        });
        let mut insert_result = Ok(());
        while let Some(batch) = rx.recv().await {
            for capture in batch {
                match repo::insert_capture(&self.pool, &capture).await {
                    Ok((capture_id, inserted)) => {
                        if inserted {
                            self.queue_capture_thumb(&capture_id, capture.mime.as_deref())
                                .await;
                        }
                    }
                    Err(err) => {
                        insert_result = Err(err);
                        break;
                    }
                }
            }
            if insert_result.is_err() {
                break;
            }
        }
        drop(rx);
        let joined = producer.await.map_err(|err| {
            IaError::Io(std::io::Error::other(format!(
                "WARC parse task failed: {err}"
            )))
        })?;
        if let Err(err) = insert_result {
            return Err(err.into());
        }
        let (records, responses) = joined?;
        // Retry HTML pages in this WARC now that all its image resources are
        // indexed, in case a page's first thumbnail pass ran before its image.
        let enqueuer = self.ingest.router().enqueuer().map(|e| e.as_ref());
        if let Err(err) = crate::capture_thumb::requeue_html_captures_for_source_ref(
            &self.pool,
            enqueuer,
            &filename,
            self.previews_enabled(),
            500,
        )
        .await
        {
            warn!(filename = %filename, error = %err, "could not requeue WARC capture thumbnails");
        }
        Ok((records, responses))
    }
}

fn parse_warc_batches(
    path: &Path,
    filename: &str,
    item_id: &str,
    blob_hash: &str,
    tx: tokio::sync::mpsc::Sender<Vec<NewCapture>>,
) -> Result<(usize, usize)> {
    const BATCH_SIZE: usize = 1000;
    let mut records = 0usize;
    let mut responses = 0usize;
    let mut captures = Vec::with_capacity(BATCH_SIZE);
    let mut reader = warc::WarcReader::new(warc::open_reader(path)?);
    loop {
        let record = match reader.next_record() {
            Ok(Some(record)) => record,
            Ok(None) => break,
            Err(err @ IaError::Io(_)) => {
                if !captures.is_empty() {
                    let _ = tx.blocking_send(std::mem::take(&mut captures));
                }
                return Err(err);
            }
            Err(err) => {
                if !captures.is_empty() {
                    let _ = tx.blocking_send(std::mem::take(&mut captures));
                }
                return Err(IaError::Warc(format!(
                    "{err}; stopped after {records} records ({responses} responses)"
                )));
            }
        };
        records += 1;
        if !record.is_capture() {
            continue;
        }
        let (Some(target), Some(timestamp)) = (record.target_uri.as_deref(), record.timestamp_14())
        else {
            continue;
        };
        responses += 1;
        let digest = format!("sha1:{}", hex::encode(sha1::Sha1::digest(&record.content)));
        let mut capture = NewCapture::new(
            target.to_string(),
            timestamp.clone(),
            "local_warc",
            Origin::WarcImport.as_str(),
        );
        capture.captured_at = record.captured_at_ms();
        capture.status = record.http_status;
        capture.mime = record.mime.clone();
        capture.digest = Some(digest);
        capture.warc_item_id = Some(item_id.to_string());
        capture.warc_blob_hash = Some(blob_hash.to_string());
        capture.warc_offset = Some(i64::try_from(record.offset).unwrap_or(i64::MAX));
        capture.warc_length = Some(i64::try_from(record.length).unwrap_or(i64::MAX));
        capture.record_type = Some(record.record_type.clone());
        capture.payload_present = localwayback_core::db::DbBool(true);
        capture.payload_size = Some(i64::try_from(record.content.len()).unwrap_or(i64::MAX));
        capture.source_ref = Some(filename.to_string());
        capture.provenance_json = Some(
            json!({
                "warc": {
                    "filename": filename,
                    "record_type": record.record_type,
                    "offset": record.offset,
                    "length": record.length,
                    "content_type": record.content_type,
                }
            })
            .to_string(),
        );
        captures.push(capture);
        if captures.len() >= BATCH_SIZE {
            if tx.blocking_send(std::mem::take(&mut captures)).is_err() {
                return Ok((records, responses));
            }
            captures.reserve(BATCH_SIZE);
        }
    }
    if !captures.is_empty() {
        let _ = tx.blocking_send(captures);
    }
    Ok((records, responses))
}

struct CdxOutcome {
    inserted: bool,
    payload: bool,
}

fn non_empty(value: &str) -> Option<String> {
    (!value.trim().is_empty()).then(|| value.trim().to_string())
}

fn safe_filename(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or("file");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(96)
        .collect();
    if cleaned.is_empty() {
        "file".to_string()
    } else {
        cleaned
    }
}

fn capture_filename(url: &str, timestamp: &str) -> String {
    let name = url
        .parse::<url::Url>()
        .ok()
        .and_then(|url| {
            url.path_segments()
                .and_then(|mut segments| segments.next_back().map(str::to_string))
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "index.html".to_string());
    format!("{timestamp}-{}", safe_filename(&name))
}

/// Recompute digests for one file (used by tests and the doctor).
pub async fn file_digests(path: &Path) -> Result<FileDigests> {
    checksums::digest_file(path).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filenames_are_reduced_to_a_safe_basename() {
        assert_eq!(safe_filename("dir/a b.pdf"), "a_b.pdf");
        assert_eq!(safe_filename("../etc/passwd"), "passwd");
        assert_eq!(
            capture_filename("http://example.com/a/index.html", "19980101000000"),
            "19980101000000-index.html"
        );
    }
}
