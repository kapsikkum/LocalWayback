//! Metadata ingest: validated `.torrent` files, magnets and Internet Archive
//! `_archive.torrent` URLs.
//!
//! Nothing here fetches payload bytes from a swarm, a web seed or the DHT.

use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use localwayback_core::domain::Origin;
use localwayback_core::ids::now_ms;
use localwayback_core::repos::audit;
use localwayback_ingest::{IngestRequest, IngestService};
use localwayback_storage::BlobReader;
use serde_json::json;
use sqlx::SqlitePool;

use crate::error::{Result, TorrentError};
use crate::magnet::{MagnetMetadata, parse_magnet};
use crate::model::{
    ParsedTorrent, ParsedTracker, SourceSpec, TorrentDetail, TorrentIngestResult, TorrentRecord,
};
use crate::parse::{MAX_TORRENT_BYTES, parse_torrent};
use crate::repo::{self, NewTorrent};

const ACTOR: &str = "torrent";

pub struct TorrentService {
    pool: SqlitePool,
    ingest: Arc<IngestService>,
    client: reqwest::Client,
}

impl TorrentService {
    pub fn new(pool: SqlitePool, ingest: Arc<IngestService>) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .user_agent(concat!("LocalWayback/", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_default();
        Self {
            pool,
            ingest,
            client,
        }
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub async fn add_file(&self, path: &Path) -> Result<TorrentIngestResult> {
        let metadata = tokio::fs::symlink_metadata(path).await?;
        if metadata.file_type().is_symlink() {
            return Err(TorrentError::Invalid(
                "refusing to import a symlink as a torrent".to_string(),
            ));
        }
        if !metadata.is_file() {
            return Err(TorrentError::Invalid(
                "torrent path is not a regular file".to_string(),
            ));
        }
        if metadata.len() > MAX_TORRENT_BYTES as u64 {
            return Err(TorrentError::TooLarge);
        }
        let bytes = tokio::fs::read(path).await?;
        if bytes.len() > MAX_TORRENT_BYTES {
            return Err(TorrentError::TooLarge);
        }
        let filename = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "upload.torrent".to_string());
        let source = SourceSpec::upload(path.to_string_lossy().to_string());
        self.add_bytes(bytes, &filename, source, ACTOR).await
    }

    pub async fn add_bytes(
        &self,
        bytes: Vec<u8>,
        filename: &str,
        source: SourceSpec,
        actor: &str,
    ) -> Result<TorrentIngestResult> {
        let parsed = match parse_torrent(&bytes) {
            Ok(parsed) => parsed,
            Err(err) => {
                self.record_reject(&source, actor, &err.to_string()).await;
                return Err(err);
            }
        };
        if let Some(existing) = self.find_existing(&parsed).await? {
            return self.merge_existing(existing, &source).await;
        }
        self.insert_new(parsed, bytes, filename, source, actor)
            .await
    }

    pub async fn add_magnet(&self, uri: &str) -> Result<TorrentIngestResult> {
        let metadata = match parse_magnet(uri) {
            Ok(metadata) => metadata,
            Err(err) => {
                self.record_reject(&SourceSpec::magnet(uri), ACTOR, &err.to_string())
                    .await;
                return Err(err);
            }
        };
        if let Some(existing) = self.find_by_any_hash(&metadata).await? {
            return self.merge_magnet(existing, uri).await;
        }
        self.insert_magnet(metadata, uri).await
    }

    pub async fn add_ia(&self, identifier: &str) -> Result<TorrentIngestResult> {
        let identifier = validate_ia_identifier(identifier)?;
        let url = format!("https://archive.org/download/{identifier}/{identifier}_archive.torrent");
        let source = SourceSpec::ia(identifier);
        let response = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|err| TorrentError::Remote(format!("could not fetch {url}: {err}")))?;
        if !response.status().is_success() {
            return Err(TorrentError::Remote(format!(
                "{url} returned HTTP {}",
                response.status()
            )));
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_TORRENT_BYTES as u64)
        {
            return Err(TorrentError::TooLarge);
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|err| TorrentError::Remote(format!("could not read {url}: {err}")))?;
        if bytes.len() > MAX_TORRENT_BYTES {
            return Err(TorrentError::TooLarge);
        }
        let filename = format!("{identifier}_archive.torrent");
        self.add_bytes(bytes.to_vec(), &filename, source, ACTOR)
            .await
    }

    pub async fn detail(&self, info_hash: &str) -> Result<Option<TorrentDetail>> {
        repo::detail(&self.pool, info_hash).await
    }

    pub async fn show(&self, info_hash: &str) -> Result<TorrentRecord> {
        repo::get(&self.pool, info_hash)
            .await?
            .ok_or_else(|| TorrentError::NotFound(info_hash.to_string()))
    }

    async fn find_existing(&self, parsed: &ParsedTorrent) -> Result<Option<TorrentRecord>> {
        if let Some(found) = repo::get(&self.pool, &parsed.info_hash).await? {
            return Ok(Some(found));
        }
        if let Some(v2) = &parsed.info_hash_v2
            && let Some(found) = repo::get(&self.pool, v2).await?
        {
            return Ok(Some(found));
        }
        Ok(None)
    }

    async fn find_by_any_hash(&self, metadata: &MagnetMetadata) -> Result<Option<TorrentRecord>> {
        if let Some(hash) = &metadata.info_hash_v1
            && let Some(found) = repo::get(&self.pool, hash).await?
        {
            return Ok(Some(found));
        }
        if let Some(hash) = &metadata.info_hash_v2
            && let Some(found) = repo::get(&self.pool, hash).await?
        {
            return Ok(Some(found));
        }
        Ok(None)
    }

    async fn merge_existing(
        &self,
        existing: TorrentRecord,
        source: &SourceSpec,
    ) -> Result<TorrentIngestResult> {
        let now = now_ms();
        // A duplicate info hash only refreshes recency and provenance. Files,
        // trackers and blob hashes are never rewritten.
        repo::touch(&self.pool, &existing.info_hash, now).await?;
        repo::add_source(
            &self.pool,
            &existing.info_hash,
            &source.source_kind,
            &source.source_ref,
            now,
        )
        .await?;
        let updated = repo::get(&self.pool, &existing.info_hash)
            .await?
            .unwrap_or(existing);
        Ok(result_from(&updated, None, true))
    }

    async fn merge_magnet(
        &self,
        existing: TorrentRecord,
        uri: &str,
    ) -> Result<TorrentIngestResult> {
        let now = now_ms();
        repo::touch(&self.pool, &existing.info_hash, now).await?;
        repo::add_source(&self.pool, &existing.info_hash, "magnet", uri, now).await?;
        let updated = repo::get(&self.pool, &existing.info_hash)
            .await?
            .unwrap_or(existing);
        Ok(result_from(&updated, None, true))
    }

    async fn insert_new(
        &self,
        parsed: ParsedTorrent,
        bytes: Vec<u8>,
        filename: &str,
        source: SourceSpec,
        actor: &str,
    ) -> Result<TorrentIngestResult> {
        let now = now_ms();
        let item = self
            .ingest_torrent(&parsed, &bytes, filename, &source, actor)
            .await?;
        let magnet = parsed.magnet();
        let new = NewTorrent {
            info_hash: &parsed.info_hash,
            info_hash_v2: parsed.info_hash_v2.as_deref(),
            name: &parsed.name,
            total_bytes: parsed.total_bytes,
            piece_length: parsed.piece_length,
            torrent_blob_hash: Some(&item.blob_hash),
            magnet: Some(&magnet),
            comment: parsed.comment.as_deref(),
            created_by: parsed.created_by.as_deref(),
            creation_date: parsed.creation_date,
            private: parsed.private,
            is_hybrid: parsed.is_hybrid,
            state: "indexed",
            download_policy: "metadata",
            source: &source.source,
            source_ref: Some(&source.source_ref),
            kind: &parsed.kind,
            indexed: true,
        };
        repo::insert(&self.pool, &new, now).await?;
        repo::insert_files(&self.pool, &parsed.info_hash, &parsed.files, now).await?;
        repo::insert_trackers(&self.pool, &parsed.info_hash, &parsed.trackers, now).await?;
        repo::insert_webseeds(&self.pool, &parsed.info_hash, &parsed.webseeds, now).await?;
        repo::add_source(
            &self.pool,
            &parsed.info_hash,
            &source.source_kind,
            &source.source_ref,
            now,
        )
        .await?;

        audit::append(
            &self.pool,
            actor,
            "torrent.index",
            Some("torrent"),
            Some(&parsed.info_hash),
            Some(
                &json!({
                    "source": source.source.clone(),
                    "source_ref": source.source_ref.clone(),
                    "files": parsed.files.len(),
                    "bytes": parsed.total_bytes,
                    "blob": item.blob_hash.clone(),
                })
                .to_string(),
            ),
            None,
        )
        .await?;

        let record = repo::get(&self.pool, &parsed.info_hash)
            .await?
            .ok_or_else(|| TorrentError::NotFound(parsed.info_hash.clone()))?;
        Ok(result_from(&record, Some(item.item_id), false))
    }

    async fn insert_magnet(
        &self,
        metadata: MagnetMetadata,
        uri: &str,
    ) -> Result<TorrentIngestResult> {
        let now = now_ms();
        let primary = metadata
            .primary_hash()
            .ok_or_else(|| TorrentError::InvalidMagnet("no hash".to_string()))?
            .to_string();
        let name = metadata
            .name
            .clone()
            .unwrap_or_else(|| format!("magnet {}", &primary[..primary.len().min(12)]));
        let trackers: Vec<ParsedTracker> = metadata
            .trackers
            .iter()
            .enumerate()
            .map(|(tier, url)| ParsedTracker {
                url: url.clone(),
                tier: i64::try_from(tier).unwrap_or(i64::MAX),
                kind: "magnet".to_string(),
            })
            .collect();
        let new = NewTorrent {
            info_hash: &primary,
            info_hash_v2: metadata.info_hash_v2.as_deref(),
            name: &name,
            total_bytes: metadata.exact_length.unwrap_or(0),
            piece_length: None,
            torrent_blob_hash: None,
            magnet: Some(uri),
            comment: None,
            created_by: None,
            creation_date: None,
            private: false,
            is_hybrid: metadata.info_hash_v1.is_some() && metadata.info_hash_v2.is_some(),
            state: "discovered",
            download_policy: "metadata",
            source: "magnet",
            source_ref: Some(uri),
            kind: "other",
            indexed: false,
        };
        repo::insert(&self.pool, &new, now).await?;
        repo::insert_trackers(&self.pool, &primary, &trackers, now).await?;
        repo::insert_webseeds(&self.pool, &primary, &metadata.webseeds, now).await?;
        repo::add_source(&self.pool, &primary, "magnet", uri, now).await?;
        audit::append(
            &self.pool,
            ACTOR,
            "torrent.magnet",
            Some("torrent"),
            Some(&primary),
            Some(&json!({ "magnet": uri }).to_string()),
            None,
        )
        .await?;
        let record = repo::get(&self.pool, &primary)
            .await?
            .ok_or_else(|| TorrentError::NotFound(primary.clone()))?;
        Ok(result_from(&record, None, false))
    }

    async fn ingest_torrent(
        &self,
        parsed: &ParsedTorrent,
        bytes: &[u8],
        filename: &str,
        source: &SourceSpec,
        actor: &str,
    ) -> Result<localwayback_ingest::IngestOutcome> {
        let name = if filename.to_ascii_lowercase().ends_with(".torrent") {
            filename.to_string()
        } else {
            format!("{}.torrent", parsed.info_hash)
        };
        let mut request = IngestRequest::new(name);
        request.claimed_mime = Some("application/x-bittorrent".to_string());
        request.title = Some(format!("{} (.torrent)", parsed.name));
        request.origin = Origin::Torrent.as_str().to_string();
        request.source_type = "torrent".to_string();
        request.source_ref = Some(source.source_ref.clone());
        request.actor = actor.to_string();
        request.provenance_json = Some(
            json!({
                "torrent_info_hash": parsed.info_hash.clone(),
                "torrent_info_hash_v2": parsed.info_hash_v2.clone(),
                "torrent_source": source.source.clone(),
                "torrent_source_ref": source.source_ref.clone(),
                "metadata_only": true,
            })
            .to_string(),
        );
        let reader: BlobReader = Box::pin(Cursor::new(bytes.to_vec()));
        let outcome = self.ingest.ingest_stream(reader, request).await?;
        Ok(outcome)
    }

    async fn record_reject(&self, source: &SourceSpec, actor: &str, reason: &str) {
        let detail = json!({
            "source": source.source.clone(),
            "source_kind": source.source_kind.clone(),
            "source_ref": truncate(&source.source_ref, 512),
            "reason": reason,
        })
        .to_string();
        if let Err(err) = audit::append(
            &self.pool,
            actor,
            "torrent.reject",
            Some("torrent"),
            None,
            Some(&detail),
            None,
        )
        .await
        {
            tracing::warn!(error = %err, "could not record torrent rejection");
        }
    }
}

fn result_from(
    record: &TorrentRecord,
    item_id: Option<String>,
    deduplicated: bool,
) -> TorrentIngestResult {
    TorrentIngestResult {
        info_hash: record.info_hash.clone(),
        info_hash_v2: record.info_hash_v2.clone(),
        name: record.name.clone(),
        state: record.state.clone(),
        file_count: record.file_count,
        total_bytes: record.total_bytes,
        torrent_blob_hash: record.torrent_blob_hash.clone(),
        item_id,
        deduplicated,
    }
}

fn truncate(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

fn validate_ia_identifier(value: &str) -> Result<&str> {
    let value = value.trim();
    if value.is_empty() || value.len() > 256 {
        return Err(TorrentError::Invalid(
            "internet archive identifier must be 1..=256 characters".to_string(),
        ));
    }
    if !value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    {
        return Err(TorrentError::Invalid(
            "internet archive identifier contains unsupported characters".to_string(),
        ));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_ia_identifiers_with_path_separators() {
        assert!(validate_ia_identifier("good_item-1.2").is_ok());
        assert!(validate_ia_identifier("../etc/passwd").is_err());
        assert!(validate_ia_identifier("a/b").is_err());
        assert!(validate_ia_identifier("").is_err());
    }
}
