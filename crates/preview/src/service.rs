//! The render service: registry dispatch, staging, timeouts, cache and LRU.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::config::PreviewConfig;
use crate::error::{PreviewError, Result};
use crate::input::{BlobReader, StagedInput, TempKeeper};
use crate::kind::{Kind, extension_for_mime};

/// A render request derived from sniffed metadata.
#[derive(Debug, Clone)]
pub struct PreviewRequest<'a> {
    pub blob_hash: &'a str,
    pub mime: &'a str,
    pub media_kind: &'a str,
    pub filename: Option<&'a str>,
    pub size: u64,
}

#[derive(Debug, Clone)]
struct OwnedRequest {
    blob_hash: String,
    mime: String,
    media_kind: String,
    filename: Option<String>,
    size: u64,
}

impl OwnedRequest {
    fn from_request(req: &PreviewRequest<'_>) -> Result<Self> {
        let blob_hash = normalize_hash(req.blob_hash)?;
        let filename = req.filename.map(|name| {
            let mut name = name.to_string();
            if name.len() > 1024 {
                name.truncate(1024);
            }
            name
        });
        Ok(Self {
            blob_hash,
            mime: req.mime.to_string(),
            media_kind: req.media_kind.to_string(),
            filename,
            size: req.size,
        })
    }

    fn as_request(&self) -> PreviewRequest<'_> {
        PreviewRequest {
            blob_hash: &self.blob_hash,
            mime: &self.mime,
            media_kind: &self.media_kind,
            filename: self.filename.as_deref(),
            size: self.size,
        }
    }
}

/// One cached (or freshly produced) derivative.
#[derive(Debug, Clone, Serialize)]
pub struct DerivativeRecord {
    pub kind: Kind,
    pub path: PathBuf,
    pub bytes: u64,
    pub mime: &'static str,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub text: Option<String>,
    pub meta: Value,
}

/// A previewer in the ordered registry.
///
/// The service picks the first previewer whose `supports` returns true, so
/// ordering is significant (for example `markdown` before `text`).
#[async_trait]
pub trait Previewer: Send + Sync {
    /// Stable id, used for timeouts and logs.
    fn id(&self) -> &'static str;

    /// Whether this previewer claims the input. Must be cheap: no I/O.
    fn supports(&self, req: &PreviewRequest<'_>) -> bool;

    /// Every kind this previewer can emit. Used for cache probing and cleanup.
    /// A previewer may emit a subset (for example a PDF previewer without
    /// `pdftoppm` emits only text).
    fn kinds(&self) -> &'static [Kind];

    /// Render into `input.work_dir()` and return records whose paths point
    /// there. The service commits them to the cache.
    async fn render(&self, input: StagedInput) -> Result<Vec<DerivativeRecord>>;
}

#[derive(Debug, Clone)]
struct CacheEntry {
    derivative: PathBuf,
    meta_path: PathBuf,
    bytes: u64,
    last_used: u64,
}

#[derive(Debug)]
struct CacheState {
    entries: HashMap<(String, Kind), CacheEntry>,
    tick: u64,
    total_bytes: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct MetaFile {
    kind: Kind,
    params_hash: String,
    mime: String,
    bytes: u64,
    width: Option<u32>,
    height: Option<u32>,
    text: Option<String>,
    meta: Value,
    file: String,
}

/// Preview engine. Build once at startup and share behind an `Arc`.
pub struct PreviewService {
    config: Arc<PreviewConfig>,
    previewers: Vec<Arc<dyn Previewer>>,
    semaphore: Arc<Semaphore>,
    cache: Arc<Mutex<CacheState>>,
    over_budget_warned: AtomicBool,
}

impl std::fmt::Debug for PreviewService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreviewService")
            .field("derived_dir", &self.config.derived_dir)
            .field("previewers", &self.previewers.len())
            .field("concurrency", &self.config.concurrency)
            .finish()
    }
}

impl PreviewService {
    /// Build the service, create the cache directories and load the cache index.
    pub fn new(mut config: PreviewConfig) -> Result<Self> {
        config.validate().map_err(PreviewError::Config)?;

        std::fs::create_dir_all(&config.derived_dir)?;
        let canonical = std::fs::canonicalize(&config.derived_dir).map_err(|err| {
            PreviewError::Config(format!(
                "cannot canonicalize derived_dir {:?}: {err}",
                config.derived_dir
            ))
        })?;
        config.derived_dir = canonical;
        std::fs::create_dir_all(config.derived_dir.join("tmp"))?;

        let config = Arc::new(config);
        let cache = Arc::new(Mutex::new(scan_cache(&config)?));
        let previewers = crate::previewers::registry(Arc::clone(&config));

        Ok(Self {
            semaphore: Arc::new(Semaphore::new(config.concurrency)),
            config,
            previewers,
            cache,
            over_budget_warned: AtomicBool::new(false),
        })
    }

    /// Engine configuration.
    pub fn config(&self) -> &PreviewConfig {
        &self.config
    }

    /// Registered previewer ids in resolution order.
    pub fn previewer_ids(&self) -> Vec<&'static str> {
        self.previewers.iter().map(|p| p.id()).collect()
    }

    /// Render a blob. Returns all derivative records, from cache when every
    /// expected kind is present.
    pub async fn render(
        &self,
        req: &PreviewRequest<'_>,
        reader: BlobReader,
    ) -> Result<Vec<DerivativeRecord>> {
        let owned = OwnedRequest::from_request(req)?;
        if owned.size > self.config.max_input_bytes {
            return Err(PreviewError::InputTooLarge {
                size: owned.size,
                max: self.config.max_input_bytes,
            });
        }

        let previewer = self
            .previewers
            .iter()
            .find(|p| p.supports(&owned.as_request()))
            .cloned()
            .ok_or(PreviewError::NoPreviewer)?;

        if let Some(records) = self
            .try_cached_all(&owned.blob_hash, previewer.kinds())
            .await?
        {
            self.clear_failed_kinds(&owned.blob_hash, previewer.kinds())
                .await;
            return Ok(records);
        }

        let permit = self.acquire_slot().await?;

        // Another render may have committed while we waited.
        if let Some(records) = self
            .try_cached_all(&owned.blob_hash, previewer.kinds())
            .await?
        {
            self.clear_failed_kinds(&owned.blob_hash, previewer.kinds())
                .await;
            drop(permit);
            return Ok(records);
        }

        let input = self.spool(&owned, reader).await?;
        let work_dir = input.work_dir().to_path_buf();
        let keeper = input.keeper();
        let id = previewer.id();
        let budget = self.config.timeout_for(id);

        let outcome = tokio::time::timeout(budget, previewer.render(input)).await;
        match outcome {
            Ok(Ok(records)) => {
                if records.is_empty() {
                    self.drop_cached(&owned.blob_hash, previewer.kinds()).await;
                    self.mark_failed_kinds(&owned.blob_hash, previewer.kinds())
                        .await;
                    drop(permit);
                    return Err(PreviewError::Internal(format!(
                        "previewer `{id}` produced no records"
                    )));
                }
                let keeper: Arc<TempKeeper> = keeper;
                match self
                    .commit(
                        &owned.blob_hash,
                        previewer.as_ref(),
                        records,
                        &work_dir,
                        &keeper,
                    )
                    .await
                {
                    Ok(records) => {
                        self.clear_failed_kinds(&owned.blob_hash, previewer.kinds())
                            .await;
                        drop(permit);
                        Ok(records)
                    }
                    Err(err) => {
                        self.drop_cached(&owned.blob_hash, previewer.kinds()).await;
                        if negative_cache_error(&err) {
                            self.mark_failed_kinds(&owned.blob_hash, previewer.kinds())
                                .await;
                        }
                        drop(permit);
                        Err(err)
                    }
                }
            }
            Ok(Err(err)) => {
                self.drop_cached(&owned.blob_hash, previewer.kinds()).await;
                if negative_cache_error(&err) {
                    self.mark_failed_kinds(&owned.blob_hash, previewer.kinds())
                        .await;
                }
                drop(permit);
                Err(err)
            }
            Err(_) => {
                self.drop_cached(&owned.blob_hash, previewer.kinds()).await;
                drop(permit);
                Err(PreviewError::Timeout {
                    what: format!("previewer `{id}`"),
                    secs: budget.as_secs_f64(),
                })
            }
        }
    }

    /// Whether a recent terminal render failure marker exists for this
    /// blob/kind. Markers expire after 24 hours.
    pub async fn failed(&self, blob_hash: &str, kind: Kind) -> bool {
        let Ok(hash) = normalize_hash(blob_hash) else {
            return false;
        };
        let path = self.failure_path(&hash, kind);
        let Ok(meta) = tokio::fs::metadata(&path).await else {
            return false;
        };
        let fresh = meta
            .modified()
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age < FAILURE_MARKER_TTL);
        if !fresh {
            let _ = tokio::fs::remove_file(&path).await;
        }
        fresh
    }

    /// Record a terminal render failure for a blob/kind.
    pub async fn mark_failed(&self, blob_hash: &str, kind: Kind) {
        let Ok(hash) = normalize_hash(blob_hash) else {
            return;
        };
        let path = self.failure_path(&hash, kind);
        if let Some(parent) = path.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        let _ = tokio::fs::write(path, b"failed").await;
    }

    /// Clear a failure marker, for example after an explicit retry succeeds.
    pub async fn clear_failed(&self, blob_hash: &str, kind: Kind) {
        let Ok(hash) = normalize_hash(blob_hash) else {
            return;
        };
        let _ = tokio::fs::remove_file(self.failure_path(&hash, kind)).await;
    }

    async fn mark_failed_kinds(&self, hash: &str, kinds: &[Kind]) {
        for kind in kinds {
            self.mark_failed(hash, *kind).await;
        }
    }

    async fn clear_failed_kinds(&self, hash: &str, kinds: &[Kind]) {
        for kind in kinds {
            self.clear_failed(hash, *kind).await;
        }
    }

    fn failure_path(&self, hash: &str, kind: Kind) -> PathBuf {
        self.config
            .derived_dir
            .join("failures")
            .join(kind.as_str())
            .join(hash)
    }

    /// Look up one cached derivative. Returns `None` when absent or invalid.
    pub async fn cached(&self, blob_hash: &str, kind: Kind) -> Result<Option<DerivativeRecord>> {
        let hash = normalize_hash(blob_hash)?;
        let Some((entry, meta)) = self.cached_entry(&hash, kind).await? else {
            return Ok(None);
        };
        Ok(Some(DerivativeRecord {
            kind,
            path: entry.derivative,
            bytes: entry.bytes,
            mime: static_mime(&meta.mime).unwrap_or_else(|| kind.default_mime()),
            width: meta.width,
            height: meta.height,
            text: meta.text,
            meta: meta.meta,
        }))
    }

    /// Remove every derivative and failure marker for a blob hash.
    pub async fn purge_blob(&self, blob_hash: &str) -> Result<()> {
        let hash = normalize_hash(blob_hash)?;
        self.drop_cached(&hash, &Kind::ALL).await;
        for kind in Kind::ALL {
            let _ = tokio::fs::remove_file(self.failure_path(&hash, kind)).await;
        }
        Ok(())
    }

    async fn acquire_slot(&self) -> Result<OwnedSemaphorePermit> {
        let queue = self.config.timeouts.queue;
        match tokio::time::timeout(queue, Arc::clone(&self.semaphore).acquire_owned()).await {
            Ok(Ok(permit)) => Ok(permit),
            Ok(Err(_)) => Err(PreviewError::Internal("preview semaphore closed".into())),
            Err(_) => Err(PreviewError::Busy(format!("{queue:?}"))),
        }
    }

    async fn try_cached_all(
        &self,
        blob_hash: &str,
        kinds: &[Kind],
    ) -> Result<Option<Vec<DerivativeRecord>>> {
        let mut records = Vec::with_capacity(kinds.len());
        for kind in kinds {
            match self.cached(blob_hash, *kind).await? {
                Some(record) => records.push(record),
                None => return Ok(None),
            }
        }
        Ok(Some(records))
    }

    async fn cached_entry(&self, hash: &str, kind: Kind) -> Result<Option<(CacheEntry, MetaFile)>> {
        let meta_path = {
            let mut state = self.cache.lock();
            state.tick += 1;
            let tick = state.tick;
            match state.entries.get_mut(&(hash.to_string(), kind)) {
                Some(entry) => {
                    entry.last_used = tick;
                    entry.meta_path.clone()
                }
                None => return Ok(None),
            }
        };

        let bytes = match tokio::fs::read(&meta_path).await {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.forget(hash, kind);
                return Ok(None);
            }
            Err(err) => return Err(err.into()),
        };
        let meta: MetaFile = match serde_json::from_slice::<MetaFile>(&bytes) {
            Ok(meta) if meta.kind == kind && meta.params_hash == kind.params_hash() => meta,
            _ => {
                self.forget(hash, kind);
                return Ok(None);
            }
        };

        let derivative = meta_path.with_file_name(&meta.file);
        if !safe_filename(&meta.file) {
            self.forget(hash, kind);
            return Ok(None);
        }
        let actual = match tokio::fs::metadata(&derivative).await {
            Ok(actual) if actual.is_file() => actual,
            _ => {
                self.forget(hash, kind);
                return Ok(None);
            }
        };
        if actual.len() != meta.bytes {
            self.forget(hash, kind);
            return Ok(None);
        }

        let entry = {
            let mut state = self.cache.lock();
            match state.entries.get_mut(&(hash.to_string(), kind)) {
                Some(entry) => {
                    entry.bytes = actual.len();
                    entry.derivative = derivative.clone();
                    entry.clone()
                }
                None => return Ok(None),
            }
        };
        Ok(Some((entry, meta)))
    }

    fn forget(&self, hash: &str, kind: Kind) {
        let mut state = self.cache.lock();
        if let Some(entry) = state.entries.remove(&(hash.to_string(), kind)) {
            state.total_bytes = state.total_bytes.saturating_sub(entry.bytes);
        }
    }

    async fn drop_cached(&self, hash: &str, kinds: &[Kind]) {
        let mut paths = Vec::new();
        {
            let mut state = self.cache.lock();
            for kind in kinds {
                if let Some(entry) = state.entries.remove(&(hash.to_string(), *kind)) {
                    state.total_bytes = state.total_bytes.saturating_sub(entry.bytes);
                    paths.push(entry.derivative);
                    paths.push(entry.meta_path);
                }
            }
        }
        for path in paths {
            let _ = tokio::fs::remove_file(path).await;
        }
        let derived = &self.config.derived_dir;
        for kind in kinds {
            let dir = derived.join(kind.as_str()).join(hash);
            let _ = tokio::fs::remove_dir_all(&dir).await;
        }
    }

    async fn spool(&self, req: &OwnedRequest, mut reader: BlobReader) -> Result<StagedInput> {
        let tmp_root = self.config.derived_dir.join("tmp");
        let tempdir = tempfile::Builder::new()
            .prefix("render-")
            .tempdir_in(&tmp_root)
            .map_err(|err| {
                PreviewError::Cache(format!("cannot create staging directory: {err}"))
            })?;
        let work_dir = tempdir.path().to_path_buf();
        let path = work_dir.join("input.bin");
        let mut file = tokio::fs::File::create(&path).await?;
        let mut total: u64 = 0;
        let mut buf = vec![0u8; 64 * 1024];

        loop {
            let n = reader.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            if total > self.config.max_input_bytes {
                return Err(PreviewError::InputTooLarge {
                    size: total,
                    max: self.config.max_input_bytes,
                });
            }
            file.write_all(&buf[..n]).await?;
        }
        file.flush().await?;
        drop(file);

        let keeper = Arc::new(TempKeeper::new(tempdir));
        Ok(StagedInput::new(
            path,
            work_dir,
            total,
            req.blob_hash.clone(),
            req.mime.clone(),
            req.media_kind.clone(),
            req.filename.clone(),
            keeper,
        ))
    }

    async fn commit(
        &self,
        hash: &str,
        previewer: &dyn Previewer,
        records: Vec<DerivativeRecord>,
        work_dir: &Path,
        keeper: &Arc<TempKeeper>,
    ) -> Result<Vec<DerivativeRecord>> {
        // Keep the staging directory alive until every rename is done.
        let _keep = Arc::clone(keeper);
        let expected = previewer.kinds();
        let mut out = Vec::with_capacity(records.len());
        let work_root = tokio::fs::canonicalize(work_dir).await?;

        for mut record in records {
            if !expected.contains(&record.kind) {
                return Err(PreviewError::Internal(format!(
                    "previewer `{}` returned unexpected kind {:?}",
                    previewer.id(),
                    record.kind
                )));
            }
            let source = tokio::fs::canonicalize(&record.path).await?;
            if !source.starts_with(&work_root) {
                return Err(PreviewError::Internal(format!(
                    "previewer `{}` returned a path outside its work directory",
                    previewer.id()
                )));
            }
            let source_meta = tokio::fs::metadata(&source).await?;
            if !source_meta.is_file() {
                return Err(PreviewError::Internal(format!(
                    "previewer `{}` returned a non-file path",
                    previewer.id()
                )));
            }

            let kind = record.kind;
            let params = kind.params_hash();
            let ext = extension_for_mime(record.mime);
            let dir = self.config.derived_dir.join(kind.as_str()).join(hash);
            tokio::fs::create_dir_all(&dir).await?;
            let final_path = dir.join(format!("{params}.{ext}"));
            let meta_path = dir.join(format!("{params}.meta.json"));
            if !final_path.starts_with(&self.config.derived_dir) {
                return Err(PreviewError::Internal(
                    "derivative path escaped the cache root".into(),
                ));
            }

            move_atomic(&source, &final_path).await?;

            let final_meta = tokio::fs::metadata(&final_path).await?;
            record.bytes = final_meta.len();
            record.path = final_path.clone();

            if let Value::Object(map) = &mut record.meta {
                map.entry("previewer")
                    .or_insert_with(|| Value::String(previewer.id().to_string()));
            } else {
                record.meta = serde_json::json!({
                    "previewer": previewer.id(),
                    "detail": record.meta,
                });
            }

            let meta = MetaFile {
                kind,
                params_hash: params.clone(),
                mime: record.mime.to_string(),
                bytes: record.bytes,
                width: record.width,
                height: record.height,
                text: record.text.clone(),
                meta: record.meta.clone(),
                file: final_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or_else(|| PreviewError::Internal("non-UTF-8 cache filename".into()))?
                    .to_string(),
            };
            let meta_tmp = work_dir.join(format!("{params}.meta.tmp"));
            tokio::fs::write(&meta_tmp, serde_json::to_vec(&meta)?).await?;
            move_atomic(&meta_tmp, &meta_path).await?;

            let meta_len = tokio::fs::metadata(&meta_path).await?.len();
            let bytes_total = record.bytes.saturating_add(meta_len);

            self.note_entry(hash, kind, &final_path, &meta_path, bytes_total);
            out.push(record);
        }

        // Evict after every record of this render is indexed, and never evict
        // a record the caller is about to receive.
        let protected: Vec<(String, Kind)> = out
            .iter()
            .map(|record| (hash.to_string(), record.kind))
            .collect();
        for (derivative, meta) in self.evict(&protected) {
            let _ = tokio::fs::remove_file(derivative).await;
            let _ = tokio::fs::remove_file(meta).await;
        }
        Ok(out)
    }

    fn note_entry(&self, hash: &str, kind: Kind, derivative: &Path, meta_path: &Path, bytes: u64) {
        let mut state = self.cache.lock();
        state.tick += 1;
        let tick = state.tick;
        let key = (hash.to_string(), kind);
        if let Some(previous) = state.entries.remove(&key) {
            state.total_bytes = state.total_bytes.saturating_sub(previous.bytes);
        }
        state.entries.insert(
            key,
            CacheEntry {
                derivative: derivative.to_path_buf(),
                meta_path: meta_path.to_path_buf(),
                bytes,
                last_used: tick,
            },
        );
        state.total_bytes = state.total_bytes.saturating_add(bytes);
    }

    /// Evict least-recently-used entries until the cache fits, protecting the
    /// records produced by the current render. Pinned thumbnail kinds may use
    /// at most half the cache; beyond that their oldest entry is evicted too.
    fn evict(&self, protected: &[(String, Kind)]) -> Vec<(PathBuf, PathBuf)> {
        let mut state = self.cache.lock();
        let mut evicted = Vec::new();
        let mut freed = 0u64;
        let pinned_cap = self.config.cache_bytes / 2;
        let pinned_bytes = |state: &CacheState| -> u64 {
            state
                .entries
                .iter()
                .filter(|(key, _)| key.1.eviction_pinned())
                .map(|(_, entry)| entry.bytes)
                .sum()
        };
        loop {
            let pinned_now = pinned_bytes(&state);
            let over_total = state.total_bytes > self.config.cache_bytes;
            let over_pinned = pinned_now > pinned_cap;
            if !over_total && !over_pinned {
                break;
            }
            let victim = if over_pinned {
                state
                    .entries
                    .iter()
                    .filter(|(key, _)| !protected.contains(key) && key.1.eviction_pinned())
                    .min_by_key(|(_, entry)| entry.last_used)
                    .map(|(key, entry)| (key.clone(), entry.clone()))
            } else {
                state
                    .entries
                    .iter()
                    .filter(|(key, _)| !protected.contains(key) && !key.1.eviction_pinned())
                    .min_by_key(|(_, entry)| entry.last_used)
                    .map(|(key, entry)| (key.clone(), entry.clone()))
            };
            let Some((victim_key, entry)) = victim else {
                break;
            };
            state.entries.remove(&victim_key);
            state.total_bytes = state.total_bytes.saturating_sub(entry.bytes);
            freed = freed.saturating_add(entry.bytes);
            evicted.push((entry.derivative, entry.meta_path));
        }
        if !evicted.is_empty() {
            tracing::info!(
                evicted = evicted.len(),
                freed_bytes = freed,
                total_bytes = state.total_bytes,
                cache_bytes = self.config.cache_bytes,
                "preview cache evicted least-recently-used entries"
            );
        }
        let pinned_now = pinned_bytes(&state);
        if state.total_bytes > self.config.cache_bytes || pinned_now > pinned_cap {
            if !self.over_budget_warned.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    total_bytes = state.total_bytes,
                    cache_bytes = self.config.cache_bytes,
                    pinned_bytes = pinned_now,
                    pinned_cap,
                    pinned_entries = state
                        .entries
                        .iter()
                        .filter(|(key, _)| key.1.eviction_pinned())
                        .count(),
                    "preview cache is over budget; only protected entries and capped thumbnails remain"
                );
            }
        } else {
            self.over_budget_warned.store(false, Ordering::Relaxed);
        }
        evicted
    }
}

fn negative_cache_error(err: &PreviewError) -> bool {
    !matches!(
        err,
        PreviewError::Busy(_)
            | PreviewError::Timeout { .. }
            | PreviewError::Io(_)
            | PreviewError::ToolMissing(_)
            | PreviewError::NoPreviewer
    )
}

/// Terminal failure markers are honoured for one day so a later tool/config
/// change can retry without manual cache surgery.
const FAILURE_MARKER_TTL: Duration = Duration::from_secs(24 * 60 * 60);

fn scan_cache(config: &PreviewConfig) -> Result<CacheState> {
    let mut state = CacheState {
        entries: HashMap::new(),
        tick: 0,
        total_bytes: 0,
    };
    for kind in Kind::ALL {
        let kind_dir = config.derived_dir.join(kind.as_str());
        let Ok(dirs) = std::fs::read_dir(&kind_dir) else {
            continue;
        };
        for dir in dirs.flatten() {
            let hash = dir.file_name();
            let Some(hash) = hash.to_str() else {
                continue;
            };
            if normalize_hash(hash).is_err() {
                continue;
            }
            let Ok(files) = std::fs::read_dir(dir.path()) else {
                continue;
            };
            // Prefer the newest metadata file if several parameter sets exist.
            let mut best: Option<(std::time::SystemTime, MetaFile, PathBuf)> = None;
            for file in files.flatten() {
                let name = file.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if !name.ends_with(".meta.json") {
                    continue;
                }
                let Ok(bytes) = std::fs::read(file.path()) else {
                    continue;
                };
                let Ok(meta) = serde_json::from_slice::<MetaFile>(&bytes) else {
                    continue;
                };
                if meta.kind != kind
                    || meta.params_hash != kind.params_hash()
                    || !safe_filename(&meta.file)
                {
                    continue;
                }
                let derivative = file.path().with_file_name(&meta.file);
                let Ok(stat) = std::fs::metadata(&derivative) else {
                    continue;
                };
                if !stat.is_file() || stat.len() != meta.bytes {
                    continue;
                }
                let modified = stat.modified().unwrap_or(std::time::UNIX_EPOCH);
                if best.as_ref().is_none_or(|(m, _, _)| modified > *m) {
                    best = Some((modified, meta, file.path()));
                }
            }
            if let Some((_, meta, meta_path)) = best {
                let derivative = meta_path.with_file_name(&meta.file);
                let bytes = std::fs::metadata(&derivative)
                    .map(|m| m.len())
                    .unwrap_or(meta.bytes)
                    .saturating_add(std::fs::metadata(&meta_path).map(|m| m.len()).unwrap_or(0));
                state.tick += 1;
                state.total_bytes = state.total_bytes.saturating_add(bytes);
                state.entries.insert(
                    (hash.to_ascii_lowercase(), kind),
                    CacheEntry {
                        derivative,
                        meta_path,
                        bytes,
                        last_used: state.tick,
                    },
                );
            }
        }
    }
    Ok(state)
}

fn normalize_hash(hash: &str) -> Result<String> {
    let trimmed = hash.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(PreviewError::InvalidHash(hash.to_string()));
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn safe_filename(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.contains('/')
        && !name.contains('\\')
        && name != "."
        && name != ".."
        && !name.contains('\0')
}

fn static_mime(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("image/png"),
        "image/jpeg" => Some("image/jpeg"),
        "image/webp" => Some("image/webp"),
        "image/gif" => Some("image/gif"),
        "text/html" => Some("text/html"),
        "text/plain" => Some("text/plain"),
        "application/json" => Some("application/json"),
        _ => None,
    }
}

async fn move_atomic(from: &Path, to: &Path) -> Result<()> {
    match tokio::fs::rename(from, to).await {
        Ok(()) => Ok(()),
        Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
            let parent = to
                .parent()
                .ok_or_else(|| PreviewError::Cache("target has no parent".into()))?;
            tokio::fs::create_dir_all(parent).await?;
            let tmp = parent.join(format!(
                ".tmp-{}-{}",
                std::process::id(),
                from.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("derivative")
            ));
            tokio::fs::copy(from, &tmp).await?;
            tokio::fs::rename(&tmp, to).await?;
            let _ = tokio::fs::remove_file(from).await;
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_validation_is_strict() {
        assert!(normalize_hash(&"a".repeat(64)).is_ok());
        assert!(normalize_hash(&"A".repeat(64)).is_ok());
        assert!(normalize_hash(&"a".repeat(63)).is_err());
        assert!(normalize_hash(&"g".repeat(64)).is_err());
        assert!(normalize_hash("../escape").is_err());
    }

    #[test]
    fn pinned_thumbnail_kinds() {
        assert!(Kind::ImageThumb256.eviction_pinned());
        assert!(Kind::VideoPoster.eviction_pinned());
        assert!(Kind::PdfPage1.eviction_pinned());
        assert!(!Kind::ImageThumb1024.eviction_pinned());
        assert!(!Kind::FallbackPeek.eviction_pinned());
        assert!(!Kind::TextHighlight.eviction_pinned());
    }

    #[test]
    fn eviction_skips_pinned_thumbnail_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = PreviewConfig::new(dir.path().join("derived"));
        cfg.cache_bytes = 100;
        let service = PreviewService::new(cfg).expect("service");
        {
            let mut state = service.cache.lock();
            state.tick += 1;
            state.entries.insert(
                ("a".repeat(64), Kind::ImageThumb256),
                CacheEntry {
                    derivative: dir.path().join("thumb.png"),
                    meta_path: dir.path().join("thumb.meta.json"),
                    bytes: 40,
                    last_used: 1,
                },
            );
            state.tick += 1;
            state.entries.insert(
                ("b".repeat(64), Kind::FallbackPeek),
                CacheEntry {
                    derivative: dir.path().join("peek.txt"),
                    meta_path: dir.path().join("peek.meta.json"),
                    bytes: 70,
                    last_used: 2,
                },
            );
            state.total_bytes = 110;
        }
        let evicted = service.evict(&[]);
        assert_eq!(evicted.len(), 1);
        assert!(evicted[0].0.ends_with("peek.txt"));
        let state = service.cache.lock();
        assert!(
            state
                .entries
                .contains_key(&("a".repeat(64), Kind::ImageThumb256))
        );
        assert!(
            !state
                .entries
                .contains_key(&("b".repeat(64), Kind::FallbackPeek))
        );
    }

    #[test]
    fn pinned_entries_are_capped_at_half_the_cache_budget() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = PreviewConfig::new(dir.path().join("derived"));
        cfg.cache_bytes = 200;
        let service = PreviewService::new(cfg).expect("service");
        {
            let mut state = service.cache.lock();
            state.tick += 1;
            state.entries.insert(
                ("a".repeat(64), Kind::ImageThumb256),
                CacheEntry {
                    derivative: dir.path().join("old.png"),
                    meta_path: dir.path().join("old.meta.json"),
                    bytes: 60,
                    last_used: 1,
                },
            );
            state.tick += 1;
            state.entries.insert(
                ("b".repeat(64), Kind::VideoPoster),
                CacheEntry {
                    derivative: dir.path().join("new.jpg"),
                    meta_path: dir.path().join("new.meta.json"),
                    bytes: 60,
                    last_used: 2,
                },
            );
            state.total_bytes = 120;
        }
        let evicted = service.evict(&[]);
        assert_eq!(evicted.len(), 1);
        assert!(evicted[0].0.ends_with("old.png"));
        let state = service.cache.lock();
        assert!(
            !state
                .entries
                .contains_key(&("a".repeat(64), Kind::ImageThumb256))
        );
        assert!(
            state
                .entries
                .contains_key(&("b".repeat(64), Kind::VideoPoster))
        );
    }

    #[tokio::test]
    async fn failure_markers_round_trip_and_clear_on_purge() {
        let dir = tempfile::tempdir().expect("tempdir");
        let service =
            PreviewService::new(PreviewConfig::new(dir.path().join("derived"))).expect("service");
        let hash = "c".repeat(64);
        assert!(!service.failed(&hash, Kind::ImageThumb256).await);
        service.mark_failed(&hash, Kind::ImageThumb256).await;
        assert!(service.failed(&hash, Kind::ImageThumb256).await);
        service.clear_failed(&hash, Kind::ImageThumb256).await;
        assert!(!service.failed(&hash, Kind::ImageThumb256).await);
        service.mark_failed(&hash, Kind::ImageThumb256).await;
        service.purge_blob(&hash).await.expect("purge");
        assert!(!service.failed(&hash, Kind::ImageThumb256).await);
    }

    #[tokio::test]
    async fn failure_markers_expire_after_ttl() {
        let dir = tempfile::tempdir().expect("tempdir");
        let service =
            PreviewService::new(PreviewConfig::new(dir.path().join("derived"))).expect("service");
        let hash = "d".repeat(64);
        service.mark_failed(&hash, Kind::ImageThumb256).await;
        assert!(service.failed(&hash, Kind::ImageThumb256).await);
        let path = service.failure_path(&hash, Kind::ImageThumb256);
        let file = std::fs::File::options()
            .write(true)
            .open(&path)
            .expect("open marker");
        file.set_modified(SystemTime::now() - Duration::from_secs(25 * 60 * 60))
            .expect("age marker");
        assert!(!service.failed(&hash, Kind::ImageThumb256).await);
        assert!(negative_cache_error(&PreviewError::Internal("x".into())));
        assert!(!negative_cache_error(&PreviewError::NoPreviewer));
        assert!(!negative_cache_error(&PreviewError::ToolMissing(
            "ffmpeg".into()
        )));
    }

    #[test]
    fn filenames_cannot_escape() {
        assert!(safe_filename("abc.png"));
        assert!(!safe_filename("../abc.png"));
        assert!(!safe_filename("a/b.png"));
        assert!(!safe_filename(".."));
    }
}
