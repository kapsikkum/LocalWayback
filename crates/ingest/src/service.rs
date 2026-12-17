//! Ingest orchestration: uploads, detection, dedupe and transactional item
//! creation.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt;
use localwayback_core::config::UploadConfig;
use localwayback_core::domain::Origin;
use localwayback_core::ids::{new_id, now_ms};
use localwayback_core::repos::blobs::NewBlob;
use localwayback_core::repos::items::NewItem;
use localwayback_core::repos::uploads::{NewUpload, UploadRecord};
use localwayback_core::repos::{
    audit, blobs, blocked_blobs, collections, ingest_tx, items, tags, uploads, users,
};
use localwayback_storage::{BlobReader, StorageRouter};
use serde::Serialize;
use serde_json::json;
use sqlx::AnyPool;
use tokio::io::{AsyncSeekExt, AsyncWriteExt, SeekFrom};
use tracing::warn;

use crate::detect::{Detected, detect, sanitize_claimed_mime, sniff_reader};
use crate::error::{IngestError, Result};
use crate::sanitize::{SanitizedFilename, sanitize_filename};

pub const DEFAULT_PLACEMENT_KEY: &str = "default";
const MAX_TAGS: usize = 32;

#[derive(Debug, Clone)]
pub struct CreateUploadRequest {
    pub filename: String,
    pub claimed_mime: Option<String>,
    pub size_hint: Option<u64>,
    pub chunk_size: Option<u64>,
    /// Collection slug (an id is also accepted).
    pub collection: Option<String>,
    pub tags: Vec<String>,
}

/// Who is driving an upload session.
///
/// Sessions belong to the user that created them. A different non-admin user
/// gets `UploadNotFound` (404) so session ids cannot be probed. Admins reach
/// every session and are exempt from the per-user caps.
#[derive(Debug, Clone)]
pub struct UploadActor {
    /// `users.id`; `None` for the auth-disabled operator and system callers.
    pub user_id: Option<String>,
    /// Name written to audit rows.
    pub name: String,
    pub admin: bool,
}

impl UploadActor {
    /// Callers with no signed-in user: the CLI, tests and the operator when
    /// `auth.enabled = false`.
    pub fn system() -> Self {
        Self {
            user_id: None,
            name: "api".to_string(),
            admin: true,
        }
    }

    pub fn user(user_id: Option<String>, name: impl Into<String>, admin: bool) -> Self {
        Self {
            user_id,
            name: name.into(),
            admin,
        }
    }

    fn may_access(&self, upload: &UploadRecord) -> bool {
        self.admin || (self.user_id.is_some() && upload.user_id == self.user_id)
    }

    /// The user id the caps apply to, or `None` when exempt.
    fn capped_user(&self) -> Option<&str> {
        if self.admin {
            None
        } else {
            self.user_id.as_deref()
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct UploadCreated {
    pub upload_id: String,
    pub chunk_size: u64,
    pub expires_at: i64,
    pub received_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppendResult {
    pub upload_id: String,
    pub received_bytes: u64,
    pub size_hint: Option<u64>,
    pub chunk_size: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CompletedUpload {
    pub upload_id: String,
    pub item_id: String,
    pub blob_hash: String,
    pub size_bytes: u64,
    pub deduplicated: bool,
}

#[derive(Debug, Clone, Copy)]
enum UploadKind {
    Upload,
    Warc,
}

#[derive(Debug, Clone, Serialize)]
pub struct IngestOutcome {
    pub item_id: String,
    pub blob_hash: String,
    pub size_bytes: u64,
    pub detected: Detected,
    pub deduplicated: bool,
}

#[derive(Debug, Clone)]
pub struct IngestRequest {
    pub filename: String,
    pub claimed_mime: Option<String>,
    pub title: Option<String>,
    pub collection_id: Option<String>,
    pub tags: Vec<String>,
    pub origin: String,
    pub source_type: String,
    pub source_ref: Option<String>,
    pub source_path: Option<String>,
    pub placement_key: Option<String>,
    pub size_hint: Option<u64>,
    pub pinned: bool,
    pub actor: String,
    pub provenance_json: Option<String>,
}

impl IngestRequest {
    pub fn new(filename: impl Into<String>) -> Self {
        Self {
            filename: filename.into(),
            claimed_mime: None,
            title: None,
            collection_id: None,
            tags: Vec::new(),
            origin: Origin::Upload.as_str().to_string(),
            source_type: "upload".to_string(),
            source_ref: None,
            source_path: None,
            placement_key: None,
            size_hint: None,
            pinned: false,
            actor: "api".to_string(),
            provenance_json: None,
        }
    }

    pub fn for_import(filename: impl Into<String>, source_path: impl Into<String>) -> Self {
        let source_path = source_path.into();
        Self {
            origin: Origin::FolderImport.as_str().to_string(),
            source_type: "folder_import".to_string(),
            source_ref: Some(source_path.clone()),
            source_path: Some(source_path),
            actor: "cli".to_string(),
            ..Self::new(filename)
        }
    }
}

/// Parsed HTTP `Content-Range: bytes <start>-<end>/<total|*>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentRange {
    pub start: u64,
    /// Inclusive end, per HTTP semantics.
    pub end: u64,
    pub total: Option<u64>,
}

impl ContentRange {
    pub fn len(self) -> u64 {
        self.end.saturating_sub(self.start) + 1
    }

    /// A parsed range always contains at least one byte.
    pub fn is_empty(self) -> bool {
        false
    }
}

pub fn parse_content_range(value: &str) -> Result<ContentRange> {
    let value = value.trim();
    let Some(rest) = value.strip_prefix("bytes ") else {
        return Err(IngestError::InvalidUpload(
            "Content-Range must start with 'bytes '".to_string(),
        ));
    };
    let Some((range, total)) = rest.split_once('/') else {
        return Err(IngestError::InvalidUpload(
            "Content-Range must be 'bytes start-end/total'".to_string(),
        ));
    };
    let Some((start, end)) = range.split_once('-') else {
        return Err(IngestError::InvalidUpload(
            "Content-Range range must be 'start-end'".to_string(),
        ));
    };
    let start = start
        .parse::<u64>()
        .map_err(|_| IngestError::InvalidUpload("Content-Range start is not a number".into()))?;
    let end = end
        .parse::<u64>()
        .map_err(|_| IngestError::InvalidUpload("Content-Range end is not a number".into()))?;
    if end < start {
        return Err(IngestError::InvalidUpload(
            "Content-Range end is before start".to_string(),
        ));
    }
    let total = if total.trim() == "*" {
        None
    } else {
        Some(total.trim().parse::<u64>().map_err(|_| {
            IngestError::InvalidUpload("Content-Range total is not a number".into())
        })?)
    };
    if let Some(total) = total
        && end >= total
    {
        return Err(IngestError::InvalidUpload(
            "Content-Range end is outside the declared total".to_string(),
        ));
    }
    Ok(ContentRange { start, end, total })
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SweepReport {
    pub examined: u64,
    pub expired: u64,
    pub removed_files: u64,
    pub errors: u64,
}

/// Ingest service shared by the HTTP API and CLI.
pub struct IngestService {
    pool: AnyPool,
    router: Arc<StorageRouter>,
    temp_dir: PathBuf,
    uploads: UploadConfig,
    locks: parking_lot::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl IngestService {
    pub fn new(
        pool: AnyPool,
        router: Arc<StorageRouter>,
        data_dir: &Path,
        uploads: UploadConfig,
    ) -> Result<Arc<Self>> {
        let temp_dir = uploads.temp_dir(data_dir);
        std::fs::create_dir_all(&temp_dir).map_err(IngestError::Io)?;
        let temp_dir = std::fs::canonicalize(&temp_dir).map_err(IngestError::Io)?;
        Ok(Arc::new(Self {
            pool,
            router,
            temp_dir,
            uploads,
            locks: parking_lot::Mutex::new(HashMap::new()),
        }))
    }

    pub fn pool(&self) -> &AnyPool {
        &self.pool
    }

    pub fn router(&self) -> &Arc<StorageRouter> {
        &self.router
    }

    pub fn uploads_config(&self) -> &UploadConfig {
        &self.uploads
    }

    pub fn temp_dir(&self) -> &Path {
        &self.temp_dir
    }

    fn lock_for(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.lock();
        locks
            .entry(id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn forget_lock(&self, id: &str) {
        self.locks.lock().remove(id);
    }

    async fn load_upload(&self, id: &str) -> Result<UploadRecord> {
        uploads::get(&self.pool, id)
            .await?
            .ok_or_else(|| IngestError::UploadNotFound(id.to_string()))
    }

    async fn load_upload_for(&self, id: &str, actor: &UploadActor) -> Result<UploadRecord> {
        let upload = self.load_upload(id).await?;
        if actor.may_access(&upload) {
            Ok(upload)
        } else {
            Err(IngestError::UploadNotFound(id.to_string()))
        }
    }

    /// Session status for its owner (or an admin); anyone else sees 404.
    pub async fn upload_for(&self, id: &str, actor: &UploadActor) -> Result<UploadRecord> {
        self.load_upload_for(id, actor).await
    }

    async fn check_quota(
        &self,
        user_id: &str,
        pending_bytes: u64,
        exclude: Option<&str>,
    ) -> Result<()> {
        let used = uploads::quota_bytes_for_user(&self.pool, user_id, now_ms(), exclude).await?;
        let used = u64::try_from(used).unwrap_or(0);
        if used.saturating_add(pending_bytes) > self.uploads.user_quota_bytes {
            let detail = serde_json::json!({
                "user_id": user_id,
                "used_bytes": used,
                "pending_bytes": pending_bytes,
                "limit_bytes": self.uploads.user_quota_bytes,
            });
            if let Err(err) = localwayback_core::repos::notifications::insert(
                &self.pool,
                "warn",
                "quota_exceeded",
                &format!("upload quota exceeded for user {user_id}"),
                Some(&detail),
            )
            .await
            {
                tracing::warn!(user = %user_id, error = %err, "could not write quota notification");
            }
            return Err(IngestError::QuotaExceeded(format!(
                "{used} bytes used of {} allowed",
                self.uploads.user_quota_bytes
            )));
        }
        Ok(())
    }

    async fn resolve_collection(&self, value: Option<&str>) -> Result<Option<String>> {
        let Some(value) = value else {
            return Ok(None);
        };
        if value.trim().is_empty() {
            return Ok(None);
        }
        if let Some(collection) = collections::get_by_slug(&self.pool, value).await? {
            return Ok(Some(collection.id));
        }
        if let Some(collection) = collections::get(&self.pool, value).await? {
            return Ok(Some(collection.id));
        }
        Err(IngestError::CollectionNotFound(value.to_string()))
    }

    fn validate_tags(tags: &[String]) -> Result<()> {
        if tags.len() > MAX_TAGS {
            return Err(IngestError::InvalidTag(format!(
                "at most {MAX_TAGS} tags per item"
            )));
        }
        for tag in tags {
            if !tags::valid_tag(tag) {
                return Err(IngestError::InvalidTag(tag.chars().take(64).collect()));
            }
        }
        Ok(())
    }

    pub async fn create_upload(&self, request: CreateUploadRequest) -> Result<UploadCreated> {
        self.create_upload_for(request, &UploadActor::system())
            .await
    }

    pub async fn create_upload_for(
        &self,
        request: CreateUploadRequest,
        actor: &UploadActor,
    ) -> Result<UploadCreated> {
        let sanitized = sanitize_filename(&request.filename);
        let chunk_size = request.chunk_size.unwrap_or(self.uploads.chunk_size_bytes);
        if chunk_size < 64 * 1024 || chunk_size > self.uploads.max_chunk_bytes {
            return Err(IngestError::InvalidUpload(format!(
                "chunk_size must be 65536..={}",
                self.uploads.max_chunk_bytes
            )));
        }
        if let Some(size_hint) = request.size_hint
            && size_hint > self.uploads.max_upload_bytes
        {
            return Err(IngestError::TooLarge);
        }
        Self::validate_tags(&request.tags)?;
        let collection_id = self
            .resolve_collection(request.collection.as_deref())
            .await?;

        if let Some(user_id) = actor.capped_user() {
            let open = uploads::count_open_for_user(&self.pool, user_id, now_ms()).await?;
            if open >= i64::from(self.uploads.max_open_per_user) {
                return Err(IngestError::TooManyUploads(format!(
                    "at most {} unfinished uploads per user",
                    self.uploads.max_open_per_user
                )));
            }
            self.check_quota(user_id, request.size_hint.unwrap_or(0), None)
                .await?;
        }

        let id = new_id();
        let temp_path = self.temp_dir.join(format!("{id}.part"));
        let create_path = temp_path.clone();
        tokio::task::spawn_blocking(move || create_private_file(&create_path))
            .await
            .map_err(|err| IngestError::Internal(err.to_string()))?
            .map_err(IngestError::Io)?;

        let tags_json = if request.tags.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&request.tags)?)
        };
        let expires_at = now_ms()
            .saturating_add(i64::try_from(self.uploads.expires_hours).unwrap_or(24) * 3_600_000);
        let new_upload = NewUpload {
            id: id.clone(),
            user_id: actor.user_id.clone(),
            filename: sanitized.display,
            filename_raw: Some(sanitized.raw),
            claimed_mime: sanitize_claimed_mime(request.claimed_mime.as_deref()),
            size_hint: request.size_hint,
            chunk_size,
            temp_path: temp_path.to_string_lossy().to_string(),
            collection_id,
            tags_json,
            expires_at,
        };
        if let Err(err) = uploads::create(&self.pool, &new_upload).await {
            let _ = tokio::fs::remove_file(&temp_path).await;
            return Err(IngestError::Core(err));
        }
        audit::append(
            &self.pool,
            &actor.name,
            "upload.create",
            Some("upload"),
            Some(&id),
            Some(&format!(
                "{{\"filename\":\"{}\",\"chunk_size\":{chunk_size}}}",
                new_upload.filename.replace('"', "'")
            )),
            None,
        )
        .await?;

        Ok(UploadCreated {
            upload_id: id,
            chunk_size,
            expires_at,
            received_bytes: 0,
        })
    }

    /// Append one contiguous chunk. Bytes are streamed to disk; the request body
    /// is never buffered whole.
    pub async fn append_chunk<S>(
        &self,
        id: &str,
        range: ContentRange,
        body: S,
    ) -> Result<AppendResult>
    where
        S: futures::Stream<Item = io::Result<Bytes>> + Send + Unpin,
    {
        self.append_chunk_for(id, &UploadActor::system(), range, body)
            .await
    }

    pub async fn append_chunk_for<S>(
        &self,
        id: &str,
        actor: &UploadActor,
        range: ContentRange,
        mut body: S,
    ) -> Result<AppendResult>
    where
        S: futures::Stream<Item = io::Result<Bytes>> + Send + Unpin,
    {
        let lock = self.lock_for(id);
        let _guard = lock.lock().await;

        let upload = self.load_upload_for(id, actor).await?;
        if upload.state != "open" {
            return Err(IngestError::UploadGone(id.to_string()));
        }
        if upload.expires_at < now_ms() {
            let _ = uploads::mark_expired(&self.pool, id).await;
            let _ = self.remove_temp(&upload).await;
            return Err(IngestError::UploadGone(id.to_string()));
        }

        let max_upload = self.uploads.max_upload_bytes;
        let mut size_hint = upload.size_hint.and_then(|v| u64::try_from(v).ok());
        if size_hint.is_none()
            && let Some(total) = range.total
        {
            uploads::set_size_hint(&self.pool, id, total).await?;
            size_hint = Some(total);
        }
        uploads::check_chunk(
            upload.received_bytes,
            range.start,
            range.end,
            range.total,
            max_upload,
            size_hint,
        )?;
        if range.len() > self.uploads.max_chunk_bytes {
            return Err(IngestError::TooLarge);
        }

        let path = self.checked_temp_path(&upload)?;
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .await?;
        let len = file.metadata().await?.len();
        if len < range.start {
            return Err(IngestError::InvalidUpload(format!(
                "stored data ends at {len}, chunk starts at {}; restart the upload",
                range.start
            )));
        }
        if len > range.start {
            file.set_len(range.start).await?;
        }
        file.seek(SeekFrom::Start(range.start)).await?;

        let expected = range.len();
        let mut written = 0u64;
        let outcome: Result<()> = async {
            while let Some(frame) = body.next().await {
                let frame = frame?;
                if written.saturating_add(frame.len() as u64) > expected {
                    return Err(IngestError::InvalidUpload(
                        "request body is larger than Content-Range".to_string(),
                    ));
                }
                file.write_all(&frame).await?;
                written = written.saturating_add(frame.len() as u64);
            }
            if written != expected {
                return Err(IngestError::InvalidUpload(format!(
                    "request body is {written} bytes, Content-Range declares {expected}"
                )));
            }
            file.flush().await?;
            file.sync_data().await?;
            Ok(())
        }
        .await;

        if let Err(err) = outcome {
            let _ = file.set_len(range.start).await;
            let _ = file.sync_data().await;
            return Err(err);
        }

        if !uploads::advance_received(
            &self.pool,
            id,
            upload.received_bytes,
            i64::try_from(range.end.saturating_add(1)).unwrap_or(i64::MAX),
        )
        .await?
        {
            let _ = file.set_len(range.start).await;
            let _ = file.sync_data().await;
            return Err(IngestError::UploadConflict(
                "received offset changed concurrently; retry the chunk".to_string(),
            ));
        }

        Ok(AppendResult {
            upload_id: id.to_string(),
            received_bytes: range.end.saturating_add(1),
            size_hint,
            chunk_size: u64::try_from(upload.chunk_size).unwrap_or(0),
        })
    }

    pub async fn complete_upload(&self, id: &str) -> Result<CompletedUpload> {
        self.complete_upload_for(id, &UploadActor::system()).await
    }

    pub async fn complete_upload_for(
        &self,
        id: &str,
        actor: &UploadActor,
    ) -> Result<CompletedUpload> {
        self.complete_upload_mode(id, actor, UploadKind::Upload)
            .await
    }

    /// Complete a resumable upload as a WARC import item.
    pub async fn complete_warc_upload_for(
        &self,
        id: &str,
        actor: &UploadActor,
    ) -> Result<CompletedUpload> {
        self.complete_upload_mode(id, actor, UploadKind::Warc).await
    }

    /// Finish a duplicate upload by pointing it at the already-imported item
    /// and discarding its temporary bytes.
    pub async fn complete_upload_into_item_for(
        &self,
        id: &str,
        actor: &UploadActor,
        item_id: &str,
    ) -> Result<CompletedUpload> {
        let lock = self.lock_for(id);
        let _guard = lock.lock().await;

        let upload = self.load_upload_for(id, actor).await?;
        match upload.state.as_str() {
            "complete" => return self.completed_from(&upload).await,
            "aborted" | "expired" => return Err(IngestError::UploadGone(id.to_string())),
            "completing" => return self.wait_for_completion(id).await,
            "open" => {}
            other => {
                return Err(IngestError::Internal(format!(
                    "upload {id} is in unexpected state {other}"
                )));
            }
        }

        if let Some(user_id) = actor.capped_user() {
            let pending = u64::try_from(upload.received_bytes).unwrap_or(0);
            self.check_quota(user_id, pending, Some(id)).await?;
        }

        let path = self.checked_temp_path(&upload)?;
        let metadata = tokio::fs::metadata(&path).await?;
        let file_len = metadata.len();
        let received = u64::try_from(upload.received_bytes).unwrap_or(0);
        if file_len < received {
            return Err(IngestError::InvalidUpload(format!(
                "only {file_len} bytes are stored but {received} were acknowledged"
            )));
        }
        if let Some(hint) = upload.size_hint {
            let hint = u64::try_from(hint).unwrap_or(0);
            if received != hint || file_len != hint {
                return Err(IngestError::InvalidUpload(format!(
                    "upload is incomplete: received {received} of {hint} bytes"
                )));
            }
        }
        if received > self.uploads.max_upload_bytes {
            return Err(IngestError::TooLarge);
        }

        if !uploads::transition(&self.pool, id, "open", "completing").await? {
            return self.wait_for_completion(id).await;
        }
        let item = items::get(&self.pool, item_id)
            .await?
            .ok_or_else(|| IngestError::Internal(format!("reused item {item_id} is missing")))?;
        if let Err(err) = uploads::mark_complete(&self.pool, id, item_id).await {
            let _ = uploads::release_completing(&self.pool, id, &err.to_string()).await;
            return Err(err.into());
        }
        let _ = tokio::fs::remove_file(&path).await;
        let _ = audit::append(
            &self.pool,
            &actor.name,
            "upload.complete",
            Some("item"),
            Some(item_id),
            Some(&format!("{{\"upload_id\":\"{id}\",\"reused_item\":true}}")),
            None,
        )
        .await;
        self.forget_lock(id);
        Ok(CompletedUpload {
            upload_id: id.to_string(),
            item_id: item_id.to_string(),
            blob_hash: item.primary_blob_hash.unwrap_or_default(),
            size_bytes: item
                .size_bytes
                .and_then(|v| u64::try_from(v).ok())
                .unwrap_or(0),
            deduplicated: true,
        })
    }

    async fn complete_upload_mode(
        &self,
        id: &str,
        actor: &UploadActor,
        kind: UploadKind,
    ) -> Result<CompletedUpload> {
        let lock = self.lock_for(id);
        let _guard = lock.lock().await;

        let upload = self.load_upload_for(id, actor).await?;
        match upload.state.as_str() {
            "complete" => return self.completed_from(&upload).await,
            "aborted" | "expired" => return Err(IngestError::UploadGone(id.to_string())),
            "completing" => return self.wait_for_completion(id).await,
            "open" => {}
            other => {
                return Err(IngestError::Internal(format!(
                    "upload {id} is in unexpected state {other}"
                )));
            }
        }

        if let Some(user_id) = actor.capped_user() {
            let pending = u64::try_from(upload.received_bytes).unwrap_or(0);
            self.check_quota(user_id, pending, Some(id)).await?;
        }

        if !uploads::transition(&self.pool, id, "open", "completing").await? {
            return self.wait_for_completion(id).await;
        }

        match self.finish_upload(id, &actor.name, kind).await {
            Ok(completed) => {
                self.forget_lock(id);
                Ok(completed)
            }
            Err(err) => {
                let _ = uploads::release_completing(&self.pool, id, &err.to_string()).await;
                Err(err)
            }
        }
    }

    async fn wait_for_completion(&self, id: &str) -> Result<CompletedUpload> {
        for _ in 0..300 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let upload = self.load_upload(id).await?;
            match upload.state.as_str() {
                "complete" => return self.completed_from(&upload).await,
                "completing" => continue,
                "aborted" | "expired" => return Err(IngestError::UploadGone(id.to_string())),
                _ => {
                    return Err(IngestError::UploadConflict(
                        "completion was interrupted; retry".to_string(),
                    ));
                }
            }
        }
        Err(IngestError::UploadConflict(
            "timed out waiting for another completion".to_string(),
        ))
    }

    async fn completed_from(&self, upload: &UploadRecord) -> Result<CompletedUpload> {
        let item_id = upload
            .item_id
            .clone()
            .ok_or_else(|| IngestError::Internal("completed upload has no item".to_string()))?;
        let item = items::get(&self.pool, &item_id)
            .await?
            .ok_or_else(|| IngestError::Internal("completed upload item is missing".to_string()))?;
        Ok(CompletedUpload {
            upload_id: upload.id.clone(),
            item_id,
            blob_hash: item.primary_blob_hash.unwrap_or_default(),
            size_bytes: item
                .size_bytes
                .and_then(|v| u64::try_from(v).ok())
                .unwrap_or(0),
            deduplicated: true,
        })
    }

    async fn finish_upload(
        &self,
        id: &str,
        actor_name: &str,
        kind: UploadKind,
    ) -> Result<CompletedUpload> {
        let upload = self.load_upload(id).await?;
        let path = self.checked_temp_path(&upload)?;
        let file = tokio::fs::File::open(&path).await?;
        let file_len = file.metadata().await?.len();
        let received = u64::try_from(upload.received_bytes).unwrap_or(0);

        // Recover a chunk that was written but whose DB counter did not commit.
        let mut received = received;
        if file_len > received {
            if let Some(hint) = upload.size_hint
                && file_len > u64::try_from(hint).unwrap_or(u64::MAX)
            {
                return Err(IngestError::InvalidUpload(
                    "stored data exceeds the declared size".to_string(),
                ));
            }
            if !uploads::advance_received(
                &self.pool,
                id,
                upload.received_bytes,
                i64::try_from(file_len).unwrap_or(i64::MAX),
            )
            .await?
            {
                return Err(IngestError::UploadConflict(
                    "received offset changed during completion".to_string(),
                ));
            }
            received = file_len;
        } else if file_len < received {
            return Err(IngestError::InvalidUpload(format!(
                "only {file_len} bytes are stored but {received} were acknowledged"
            )));
        }

        if let Some(hint) = upload.size_hint {
            let hint = u64::try_from(hint).unwrap_or(0);
            if received != hint {
                return Err(IngestError::InvalidUpload(format!(
                    "upload is incomplete: received {received} of {hint} bytes"
                )));
            }
        }
        if received > self.uploads.max_upload_bytes {
            return Err(IngestError::TooLarge);
        }

        // Quota applies to bytes accepted through an upload. The upload row is
        // bound to the authenticated caller at creation; anonymous
        // single-operator uploads have no user and therefore no quota.
        let upload_user = match upload.user_id.as_deref() {
            Some(user_id) => users::get(&self.pool, user_id).await?,
            None => None,
        };
        if let Some(user) = upload_user.as_ref()
            && let Some(quota) = user.quota_bytes
        {
            let received_i64 = i64::try_from(received).unwrap_or(i64::MAX);
            if user.used_bytes.saturating_add(received_i64) > quota {
                let detail = serde_json::json!({
                    "user_id": user.id.clone(),
                    "used_bytes": user.used_bytes,
                    "received_bytes": received_i64,
                    "limit_bytes": quota,
                });
                if let Err(err) = localwayback_core::repos::notifications::insert(
                    &self.pool,
                    "warn",
                    "quota_exceeded",
                    &format!("upload quota exceeded for user {}", user.id),
                    Some(&detail),
                )
                .await
                {
                    tracing::warn!(user = %user.id, error = %err, "could not write quota notification");
                }
                return Err(IngestError::InvalidUpload(format!(
                    "upload would exceed the user's quota of {quota} bytes ({} used)",
                    user.used_bytes
                )));
            }
        }

        let tags: Vec<String> = upload
            .tags_json
            .as_deref()
            .and_then(|json| serde_json::from_str(json).ok())
            .unwrap_or_default();
        let (origin, source_type, source_ref, title, tags, provenance_json) = match kind {
            UploadKind::Upload => (
                Origin::Upload.as_str().to_string(),
                "upload".to_string(),
                Some(format!("upload:{id}")),
                None,
                tags,
                json!({
                    "upload_id": id,
                    "received_bytes": received,
                    "chunk_size": upload.chunk_size,
                    "client_filename": upload.filename_raw,
                })
                .to_string(),
            ),
            UploadKind::Warc => {
                let mut mapped = vec!["source:warc".to_string()];
                mapped.extend(tags.into_iter().filter(|tag| tag != "source:warc"));
                (
                    Origin::WarcImport.as_str().to_string(),
                    "warc_import".to_string(),
                    Some(upload.filename.clone()),
                    Some(format!("WARC import · {}", upload.filename)),
                    mapped,
                    json!({
                        "upload_id": id,
                        "received_bytes": received,
                        "chunk_size": upload.chunk_size,
                        "client_filename": upload.filename_raw,
                        "warc": { "filename": upload.filename },
                    })
                    .to_string(),
                )
            }
        };
        let request = IngestRequest {
            filename: upload.filename.clone(),
            claimed_mime: upload.claimed_mime.clone(),
            title,
            collection_id: upload.collection_id.clone(),
            tags,
            origin,
            source_type,
            source_ref,
            source_path: None,
            placement_key: None,
            size_hint: Some(received),
            pinned: false,
            actor: actor_name.to_string(),
            provenance_json: Some(provenance_json),
        };

        let reader: BlobReader = Box::pin(file);
        let outcome = self
            .finish_ingest(reader, request, Some(id), Some(received))
            .await?;

        if let Some(user) = upload_user.as_ref() {
            items::set_created_by(&self.pool, &outcome.item_id, &user.id).await?;
            users::add_used_bytes(
                &self.pool,
                &user.id,
                i64::try_from(received).unwrap_or(i64::MAX),
            )
            .await?;
        }

        let _ = tokio::fs::remove_file(&path).await;
        audit::append(
            &self.pool,
            actor_name,
            "upload.complete",
            Some("item"),
            Some(&outcome.item_id),
            Some(&format!(
                "{{\"upload_id\":\"{id}\",\"blob\":\"{}\",\"bytes\":{}}}",
                outcome.blob_hash, outcome.size_bytes
            )),
            None,
        )
        .await?;

        Ok(CompletedUpload {
            upload_id: id.to_string(),
            item_id: outcome.item_id,
            blob_hash: outcome.blob_hash,
            size_bytes: outcome.size_bytes,
            deduplicated: outcome.deduplicated,
        })
    }

    /// Ingest any stream (import, direct multipart upload, tests).
    pub async fn ingest_stream(
        &self,
        reader: BlobReader,
        request: IngestRequest,
    ) -> Result<IngestOutcome> {
        let size_hint = request.size_hint;
        self.finish_ingest(reader, request, None, size_hint).await
    }

    /// Direct (single-request) upload for a signed-in caller. It applies the
    /// same per-user caps and `users.quota_bytes` as a chunked upload, then
    /// records the owner and the bytes against the user.
    pub async fn ingest_direct_for(
        &self,
        reader: BlobReader,
        request: IngestRequest,
        actor: &UploadActor,
    ) -> Result<IngestOutcome> {
        let size = request.size_hint.unwrap_or(0);
        if let Some(user_id) = actor.capped_user() {
            self.check_quota(user_id, size, None).await?;
        }
        let owner = match actor.user_id.as_deref() {
            Some(user_id) => users::get(&self.pool, user_id).await?,
            None => None,
        };
        let size_i64 = i64::try_from(size).unwrap_or(i64::MAX);
        if let Some(user) = owner.as_ref()
            && let Some(quota) = user.quota_bytes
            && user.used_bytes.saturating_add(size_i64) > quota
        {
            return Err(IngestError::QuotaExceeded(format!(
                "upload would exceed the user's quota of {quota} bytes ({} used)",
                user.used_bytes
            )));
        }
        let outcome = self.ingest_stream(reader, request).await?;
        if let Some(user) = owner.as_ref() {
            items::set_created_by(&self.pool, &outcome.item_id, &user.id).await?;
            users::add_used_bytes(
                &self.pool,
                &user.id,
                i64::try_from(outcome.size_bytes).unwrap_or(i64::MAX),
            )
            .await?;
        }
        Ok(outcome)
    }

    pub async fn ingest_path(&self, path: &Path, request: IngestRequest) -> Result<IngestOutcome> {
        let metadata = tokio::fs::symlink_metadata(path).await?;
        if metadata.file_type().is_symlink() {
            return Err(IngestError::InvalidFilename(
                "refusing to import a symlink".to_string(),
            ));
        }
        if !metadata.is_file() {
            return Err(IngestError::InvalidFilename(
                "not a regular file".to_string(),
            ));
        }
        let size = metadata.len();
        let file = tokio::fs::File::open(path).await?;
        let reader: BlobReader = Box::pin(file);
        let request = IngestRequest {
            size_hint: Some(size),
            ..request
        };
        self.finish_ingest(reader, request, None, Some(size)).await
    }

    async fn finish_ingest(
        &self,
        reader: BlobReader,
        request: IngestRequest,
        upload_id: Option<&str>,
        size_hint: Option<u64>,
    ) -> Result<IngestOutcome> {
        Self::validate_tags(&request.tags)?;
        let sanitized: SanitizedFilename = sanitize_filename(&request.filename);
        if let Some(size_hint) = size_hint
            && size_hint > self.uploads.max_upload_bytes
        {
            return Err(IngestError::TooLarge);
        }
        if let Some(collection_id) = &request.collection_id
            && collections::get(&self.pool, collection_id).await?.is_none()
        {
            return Err(IngestError::CollectionNotFound(collection_id.clone()));
        }

        let (head, reader) = sniff_reader(reader).await?;
        let detected = detect(&head, &sanitized.display, request.claimed_mime.as_deref());
        let placement_key = request
            .placement_key
            .as_deref()
            .unwrap_or(DEFAULT_PLACEMENT_KEY);

        let outcome = self
            .router
            .place(reader, placement_key, size_hint, None)
            .await?;
        if let Some(partial) = &outcome.partial_error {
            warn!(
                blob = %outcome.blob_hash,
                error = %partial,
                "ingest committed with a partially finalised placement"
            );
        }

        let existed = blobs::get(&self.pool, &outcome.blob_hash).await?.is_some();
        if blocked_blobs::is_blocked(&self.pool, &outcome.blob_hash).await? {
            if !existed {
                for replica in &outcome.replicas {
                    if let Err(err) = self
                        .router
                        .delete_replica(&outcome.blob_hash, &replica.tier)
                        .await
                    {
                        warn!(
                            blob = %outcome.blob_hash,
                            tier = %replica.tier,
                            error = %err,
                            "could not remove the replica of a blocked blob"
                        );
                    }
                }
            }
            return Err(IngestError::BlockedBlob(outcome.blob_hash.clone()));
        }
        let blob = NewBlob {
            blake3_hex: outcome.blob_hash.clone(),
            sha256_hex: outcome.sha256_hex.clone(),
            size_bytes: outcome.size_bytes,
            mime: Some(detected.mime.clone()),
            media_kind: detected.media_kind.as_str().to_string(),
            format_id: None,
        };
        let replicas: Vec<(String, String, u64)> = outcome
            .replicas
            .iter()
            .map(|replica| {
                (
                    replica.tier.clone(),
                    replica.backend_key.clone(),
                    replica.bytes,
                )
            })
            .collect();

        let title = request
            .title
            .clone()
            .unwrap_or_else(|| sanitized.display.clone());
        let metadata_json = json!({
            "detected_mime": detected.mime.clone(),
            "magic": detected.magic.clone(),
            "extension": detected.extension.clone(),
            "filename_chars": sanitized.original_chars,
            "filename_had_separators": sanitized.removed_separators,
        })
        .to_string();
        let item = NewItem {
            title,
            description: None,
            original_filename: Some(sanitized.display.clone()),
            primary_blob_hash: Some(outcome.blob_hash.clone()),
            media_kind: Some(detected.media_kind.as_str().to_string()),
            mime: Some(detected.mime.clone()),
            mime_claimed: sanitize_claimed_mime(request.claimed_mime.as_deref()),
            size_bytes: i64::try_from(outcome.size_bytes).ok(),
            source_type: request.source_type.clone(),
            origin: request.origin.clone(),
            source_ref: request.source_ref.clone(),
            source_path: request.source_path.clone(),
            provenance_json: request.provenance_json.clone(),
            metadata_json: Some(metadata_json),
            visibility: "public".to_string(),
            pinned: request.pinned,
        };

        let item_id = ingest_tx::persist(
            &self.pool,
            &ingest_tx::IngestRows {
                blob: &blob,
                replicas: &replicas,
                item: &item,
                tags: &request.tags,
                collection_id: request.collection_id.as_deref(),
                upload_id,
            },
        )
        .await?;

        self.router.enqueue_placement(&outcome).await;

        if let Some(enqueuer) = self.router.enqueuer() {
            let (kind, _) = localwayback_preview::primary_for_media(
                detected.media_kind.as_str(),
                &detected.mime,
                Some(&sanitized.display),
            );
            let payload = json!({
                "item_id": item_id,
                "blob_hash": outcome.blob_hash,
                "kind": kind,
            });
            if let Err(err) = enqueuer.enqueue_job("preview_render", &payload, 20).await {
                warn!(item = %item_id, error = %err, "could not enqueue preview_render");
            }
        }

        if upload_id.is_none() {
            audit::append(
                &self.pool,
                &request.actor,
                "ingest.create",
                Some("item"),
                Some(&item_id),
                Some(&format!(
                    "{{\"blob\":\"{}\",\"bytes\":{},\"origin\":\"{}\",\"filename\":\"{}\"}}",
                    outcome.blob_hash,
                    outcome.size_bytes,
                    request.origin,
                    sanitized.display.replace('"', "'")
                )),
                None,
            )
            .await?;
        }

        Ok(IngestOutcome {
            item_id,
            blob_hash: outcome.blob_hash,
            size_bytes: outcome.size_bytes,
            detected,
            deduplicated: existed,
        })
    }

    pub async fn abort_upload(&self, id: &str) -> Result<bool> {
        self.abort_upload_for(id, &UploadActor::system()).await
    }

    pub async fn abort_upload_for(&self, id: &str, actor: &UploadActor) -> Result<bool> {
        let lock = self.lock_for(id);
        let _guard = lock.lock().await;
        let upload = self.load_upload_for(id, actor).await?;
        match upload.state.as_str() {
            "aborted" => {
                self.forget_lock(id);
                return Ok(true);
            }
            "complete" => {
                return Err(IngestError::UploadConflict(
                    "completed uploads cannot be aborted".to_string(),
                ));
            }
            "open" => {}
            "completing" => {
                if !uploads::transition(&self.pool, id, "completing", "aborted").await? {
                    return Err(IngestError::UploadConflict(
                        "completion is finishing; retry later".to_string(),
                    ));
                }
                let _ = self.remove_temp(&upload).await;
                audit::append(
                    &self.pool,
                    &actor.name,
                    "upload.abort",
                    Some("upload"),
                    Some(id),
                    None,
                    None,
                )
                .await?;
                self.forget_lock(id);
                return Ok(true);
            }
            _ => {
                return Err(IngestError::UploadGone(id.to_string()));
            }
        }

        if !uploads::mark_aborted(&self.pool, id).await? {
            return Err(IngestError::UploadConflict(
                "upload changed state concurrently".to_string(),
            ));
        }
        self.remove_temp(&upload).await?;
        audit::append(
            &self.pool,
            &actor.name,
            "upload.abort",
            Some("upload"),
            Some(id),
            None,
            None,
        )
        .await?;
        self.forget_lock(id);
        Ok(true)
    }

    /// Expire stale open uploads and remove their temp files.
    pub async fn sweep_uploads(&self) -> Result<SweepReport> {
        let mut report = SweepReport::default();
        loop {
            let stale = uploads::stale(&self.pool, now_ms(), 500).await?;
            if stale.is_empty() {
                break;
            }
            report.examined += stale.len() as u64;
            for upload in stale {
                if !uploads::mark_expired(&self.pool, &upload.id).await? {
                    continue;
                }
                report.expired += 1;
                match self.remove_temp(&upload).await {
                    Ok(()) => report.removed_files += 1,
                    Err(err) => {
                        warn!(upload = %upload.id, error = %err, "could not remove temp upload");
                        report.errors += 1;
                    }
                }
                if let Err(err) = audit::append(
                    &self.pool,
                    "system",
                    "upload.expire",
                    Some("upload"),
                    Some(&upload.id),
                    None,
                    None,
                )
                .await
                {
                    warn!(upload = %upload.id, error = %err, "audit write failed");
                    report.errors += 1;
                }
                self.forget_lock(&upload.id);
            }
        }
        match self.sweep_stale_warc_temps().await {
            Ok(removed) => report.removed_files += removed,
            Err(err) => {
                warn!(error = %err, "could not sweep stale WARC temp files");
                report.errors += 1;
            }
        }
        Ok(report)
    }

    /// Remove `tmp/warc/*.part` files left behind by interrupted uploads.
    /// Both the multipart fallback and the chunked indexing job stage files
    /// there; anything older than 24 hours is safe to discard.
    pub async fn sweep_stale_warc_temps(&self) -> Result<u64> {
        let Some(parent) = self.temp_dir.parent() else {
            return Ok(0);
        };
        let directory = parent.join("warc");
        let mut entries = match tokio::fs::read_dir(&directory).await {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(err.into()),
        };
        let max_age = Duration::from_secs(24 * 60 * 60);
        let mut removed = 0u64;
        loop {
            let entry = match entries.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(err) => return Err(err.into()),
            };
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("part") {
                continue;
            }
            let metadata = match entry.metadata().await {
                Ok(metadata) => metadata,
                Err(_) => continue,
            };
            if !metadata.is_file() {
                continue;
            }
            let stale = metadata
                .modified()
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age >= max_age);
            if stale && tokio::fs::remove_file(&path).await.is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }

    async fn remove_temp(&self, upload: &UploadRecord) -> Result<()> {
        let path = self.checked_temp_path(upload)?;
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    fn checked_temp_path(&self, upload: &UploadRecord) -> Result<PathBuf> {
        let path = PathBuf::from(&upload.temp_path);
        if !path.starts_with(&self.temp_dir) {
            return Err(IngestError::Internal(
                "upload temp path escaped the upload directory".to_string(),
            ));
        }
        Ok(path)
    }

    /// Compact outcome for tests and callers that only need counts.
    pub async fn upload_stats(&self) -> Result<Vec<(String, i64)>> {
        Ok(uploads::count_by_state(&self.pool).await?)
    }
}

fn create_private_file(path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Convenience: derive the display name used for a direct upload.
pub fn display_name(filename: &str) -> String {
    sanitize_filename(filename).display
}

/// Re-export for the HTTP layer.
pub use localwayback_core::config::UploadConfig as UploadLimits;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_content_range() {
        assert_eq!(
            parse_content_range("bytes 0-99/100").ok(),
            Some(ContentRange {
                start: 0,
                end: 99,
                total: Some(100)
            })
        );
        assert_eq!(
            parse_content_range("bytes 100-199/*").ok(),
            Some(ContentRange {
                start: 100,
                end: 199,
                total: None
            })
        );
        assert!(parse_content_range("bytes 0-99/0").is_err());
        assert!(parse_content_range("items 0-1/2").is_err());
        assert!(parse_content_range("bytes 9-0/10").is_err());
        assert!(parse_content_range("bytes */10").is_err());
    }
}
