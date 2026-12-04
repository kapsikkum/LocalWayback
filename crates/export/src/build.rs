//! Streaming BagIt 1.0 and JSONL writers.
//!
//! Payload bytes go from storage to disk exactly once, in bounded chunks. No
//! blob is buffered whole. Callers build into a temporary directory and only
//! rename it into the final exports directory after every file is verified.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use localwayback_core::jobs::JobContext;
use localwayback_core::repos::blobs;
use localwayback_storage::StorageRouter;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::error::{ExportError, Result};
use crate::items::{
    self, ExportItem, load_collections, load_items, load_tags, safe_component, safe_filename,
};
use crate::scope::{BuildOptions, BuildStats, ExportFormat, ExportScope};

const READ_CHUNK: usize = 64 * 1024;
const PROVENANCE_PATH: &str = "data/manifests/provenance.jsonl";

/// Build one export artifact into `dir` (which must already exist).
pub async fn build_into(
    pool: &SqlitePool,
    router: &Arc<StorageRouter>,
    scope: &ExportScope,
    format: ExportFormat,
    dir: &Path,
    options: &BuildOptions,
    ctx: Option<&JobContext>,
) -> Result<BuildStats> {
    match format {
        ExportFormat::Bagit => build_bagit(pool, router, scope, dir, options, ctx).await,
        ExportFormat::Jsonl => build_jsonl(pool, router, scope, dir, ctx).await,
    }
}

async fn build_bagit(
    pool: &SqlitePool,
    router: &Arc<StorageRouter>,
    scope: &ExportScope,
    dir: &Path,
    options: &BuildOptions,
    ctx: Option<&JobContext>,
) -> Result<BuildStats> {
    let items = load_items(pool, scope, ExportFormat::Bagit).await?;
    tokio::fs::create_dir_all(dir.join("data/items")).await?;
    tokio::fs::create_dir_all(dir.join("data/manifests")).await?;

    let mut stats = BuildStats::default();
    let mut manifest: Vec<(String, String, u64)> = Vec::new();
    let mut provenance = tokio::fs::File::create(dir.join(PROVENANCE_PATH)).await?;
    let mut provenance_hasher = Sha256::new();
    let mut provenance_bytes = 0u64;

    for item in &items {
        if ctx.is_some_and(JobContext::is_cancelled) {
            return Err(ExportError::Cancelled);
        }
        let Some(blob_hash) = item.primary_blob_hash.as_deref() else {
            continue;
        };
        let fallback = format!("item-{}", &blob_hash[..blob_hash.len().min(12)]);
        let filename = safe_filename(item.original_filename.as_deref(), &fallback);
        let rel = format!("data/items/{}/{}", safe_component(&item.id), filename);
        let path = dir.join(&rel);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let expected_size = item.blob_size.and_then(|size| u64::try_from(size).ok());
        let (sha256, bytes) = write_blob(
            router,
            blob_hash,
            &path,
            item.sha256.as_deref(),
            expected_size,
            &mut stats,
        )
        .await?;
        manifest.push((rel.clone(), sha256.clone(), bytes));

        let line = provenance_line(item, &rel, &sha256, bytes, blob_hash)?;
        provenance.write_all(line.as_bytes()).await?;
        provenance.write_all(b"\n").await?;
        provenance_hasher.update(line.as_bytes());
        provenance_hasher.update(b"\n");
        provenance_bytes = provenance_bytes.saturating_add(line.len() as u64 + 1);

        stats.items = stats.items.saturating_add(1);
        stats.bytes = stats.bytes.saturating_add(bytes);
        if let Some(ctx) = ctx {
            ctx.report_progress(&serde_json::json!({
                "phase": "payload",
                "items_done": stats.items,
                "items_total": items.len(),
                "bytes_done": stats.bytes,
            }))
            .await;
        }
    }
    provenance.flush().await?;
    drop(provenance);

    manifest.push((
        PROVENANCE_PATH.to_string(),
        hex(&provenance_hasher.finalize()),
        provenance_bytes,
    ));
    stats.bytes = stats.bytes.saturating_add(provenance_bytes);
    stats.payload_files = manifest.len() as u64;

    // Deterministic manifest order regardless of item processing order.
    manifest.sort_by(|left, right| left.0.cmp(&right.0));
    let mut manifest_text = String::new();
    for (path, sha, _) in &manifest {
        manifest_text.push_str(sha);
        manifest_text.push_str("  ");
        manifest_text.push_str(path);
        manifest_text.push('\n');
    }
    tokio::fs::write(dir.join("manifest-sha256.txt"), manifest_text.as_bytes()).await?;

    let bagit = "BagIt-Version: 1.0\nTag-File-Character-Encoding: UTF-8\n";
    tokio::fs::write(dir.join("bagit.txt"), bagit.as_bytes()).await?;

    let date = match &options.bagging_date {
        Some(date) => date.clone(),
        None => today(),
    };
    let payload_bytes: u64 = manifest.iter().map(|(_, _, bytes)| *bytes).sum();
    let payload_count = manifest.len() as u64;
    let bag_info = format!(
        "Source-Organization: {}\n\
         External-Identifier: {}\n\
         Bagging-Date: {}\n\
         Payload-Oxum: {}.{}\n",
        clean_tag_value(&options.source_organization),
        clean_tag_value(&scope.external_identifier()),
        clean_tag_value(&date),
        payload_bytes,
        payload_count,
    );
    tokio::fs::write(dir.join("bag-info.txt"), bag_info.as_bytes()).await?;

    let mut tagmanifest = String::new();
    for name in ["bag-info.txt", "bagit.txt", "manifest-sha256.txt"] {
        let bytes = tokio::fs::read(dir.join(name)).await?;
        tagmanifest.push_str(&hex(&Sha256::digest(&bytes)));
        tagmanifest.push_str("  ");
        tagmanifest.push_str(name);
        tagmanifest.push('\n');
    }
    let tagmanifest_path = dir.join("tagmanifest-sha256.txt");
    tokio::fs::write(&tagmanifest_path, tagmanifest.as_bytes()).await?;
    stats.artifact_sha256 = hex(&Sha256::digest(tagmanifest.as_bytes()));

    Ok(stats)
}

async fn build_jsonl(
    pool: &SqlitePool,
    _router: &Arc<StorageRouter>,
    scope: &ExportScope,
    dir: &Path,
    ctx: Option<&JobContext>,
) -> Result<BuildStats> {
    let items = load_items(pool, scope, ExportFormat::Jsonl).await?;
    let ids: Vec<String> = items.iter().map(|item| item.id.clone()).collect();
    let tags = load_tags(pool, &ids).await?;
    let collections = load_collections(pool, &ids).await?;

    let path = dir.join("items.jsonl");
    let mut file = tokio::fs::File::create(&path).await?;
    let mut hasher = Sha256::new();
    let mut stats = BuildStats::default();

    for item in &items {
        if ctx.is_some_and(JobContext::is_cancelled) {
            return Err(ExportError::Cancelled);
        }
        let line = jsonl_line(
            item,
            tags.get(&item.id).cloned().unwrap_or_default(),
            collections.get(&item.id).cloned().unwrap_or_default(),
        )?;
        let bytes = line.as_bytes();
        file.write_all(bytes).await?;
        file.write_all(b"\n").await?;
        hasher.update(bytes);
        hasher.update(b"\n");
        stats.items = stats.items.saturating_add(1);
        stats.bytes = stats.bytes.saturating_add(bytes.len() as u64 + 1);
        if let Some(ctx) = ctx {
            ctx.report_progress(&serde_json::json!({
                "phase": "metadata",
                "items_done": stats.items,
                "items_total": items.len(),
                "bytes_done": stats.bytes,
            }))
            .await;
        }
    }
    file.flush().await?;
    drop(file);
    stats.payload_files = 1;
    stats.artifact_sha256 = hex(&hasher.finalize());
    Ok(stats)
}

/// Stream one blob to `path`, verify its sha256/size and count chunks.
async fn write_blob(
    router: &Arc<StorageRouter>,
    blob_hash: &str,
    path: &Path,
    expected_sha256: Option<&str>,
    expected_size: Option<u64>,
    stats: &mut BuildStats,
) -> Result<(String, u64)> {
    let mut reader = router.get(blob_hash, None).await?;
    let mut file = tokio::fs::File::create(path).await?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; READ_CHUNK];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buffer).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
        file.write_all(&buffer[..n]).await?;
        total = total.saturating_add(n as u64);
        stats.read_chunks = stats.read_chunks.saturating_add(1);
        stats.max_read_bytes = stats.max_read_bytes.max(n as u64);
    }
    file.flush().await?;
    let digest = hex(&hasher.finalize());

    if let Some(expected) = expected_sha256
        && !expected.eq_ignore_ascii_case(&digest)
    {
        return Err(ExportError::Conflict(format!(
            "blob {blob_hash} hashes to {digest}, expected {expected}"
        )));
    }
    if let Some(expected) = expected_size
        && expected != total
    {
        return Err(ExportError::Conflict(format!(
            "blob {blob_hash} has {total} bytes, expected {expected}"
        )));
    }
    Ok((digest, total))
}

fn provenance_line(
    item: &ExportItem,
    path: &str,
    sha256: &str,
    bytes: u64,
    blob_hash: &str,
) -> Result<String> {
    let value = serde_json::json!({
        "item_id": item.id,
        "path": path,
        "title": item.title,
        "origin": item.origin,
        "origin_verified": item.origin_verified,
        "source_ref": item.source_ref,
        "blake3": blob_hash,
        "sha256": sha256,
        "size": bytes,
        "provenance_json": item.provenance_value(),
    });
    Ok(serde_json::to_string(&value)?)
}

fn jsonl_line(item: &ExportItem, tags: Vec<String>, collections: Vec<String>) -> Result<String> {
    let value = serde_json::json!({
        "id": item.id,
        "title": item.title,
        "origin": item.origin,
        "origin_verified": item.origin_verified,
        "mime": item.mime,
        "size": item.effective_size(),
        "blake3": item.primary_blob_hash,
        "sha256": item.sha256,
        "source_ref": item.source_ref,
        "provenance_json": item.provenance_value(),
        "tags": tags,
        "collections": collections,
        "created_at": item.created_at,
    });
    Ok(serde_json::to_string(&value)?)
}

/// Re-read a bag's manifest and confirm every payload file exists and hashes.
pub async fn verify_bagit(dir: &Path) -> Result<u64> {
    let manifest = tokio::fs::read_to_string(dir.join("manifest-sha256.txt")).await?;
    let mut checked = 0u64;
    for line in manifest.lines() {
        let Some((expected, path)) = line.split_once("  ") else {
            return Err(ExportError::InvalidInput(format!(
                "malformed manifest line: {line:?}"
            )));
        };
        if path.contains("..") || path.starts_with('/') {
            return Err(ExportError::InvalidInput(format!(
                "unsafe manifest path: {path:?}"
            )));
        }
        let mut file = tokio::fs::File::open(dir.join(path)).await?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; READ_CHUNK];
        loop {
            let n = file.read(&mut buffer).await?;
            if n == 0 {
                break;
            }
            hasher.update(&buffer[..n]);
        }
        let actual = hex(&hasher.finalize());
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(ExportError::Conflict(format!(
                "manifest mismatch for {path}: {actual} != {expected}"
            )));
        }
        checked = checked.saturating_add(1);
    }
    Ok(checked)
}

/// Read a blob's row without touching replicas (used by estimates/tests).
pub async fn blob_meta(pool: &SqlitePool, blob_hash: &str) -> Result<Option<blobs::BlobRecord>> {
    Ok(blobs::get(pool, blob_hash).await?)
}

/// Build a temp directory path under the exports staging area.
pub fn staging_dir(data_dir: &Path, id: &str) -> PathBuf {
    data_dir.join("tmp").join("exports").join(id)
}

fn today() -> String {
    let now = time::OffsetDateTime::now_utc();
    format!(
        "{:04}-{:02}-{:02}",
        now.year(),
        u8::from(now.month()),
        now.day()
    )
}

fn clean_tag_value(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .trim()
        .to_string()
}

pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Re-exported so tests and the UI can format the same estimate.
pub use items::estimate as estimate_scope;
