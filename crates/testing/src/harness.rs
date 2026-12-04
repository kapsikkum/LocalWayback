//! Integration-test harness: temporary SQLite database, local tiers, job queue
//! and deterministic streaming readers.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use localwayback_core::config::{Config, PlacementRule, TierConfig};
use localwayback_core::db;
use localwayback_core::domain::PlacementMode;
use localwayback_core::jobs::{JobQueue, JobRegistry};
use localwayback_storage::StorageRouter;
use localwayback_storage::backend::{BlobReader, StorageBackend};
use localwayback_storage::integrity::{Digests, DualHasher};
use localwayback_storage::jobs::register_storage_jobs;
use localwayback_storage::router::PlacementReceipt;
use sqlx::SqlitePool;
use tempfile::TempDir;
use tokio::io::{AsyncRead, ReadBuf};

/// A booted test instance.
pub struct TestEnv {
    pub dir: TempDir,
    pub config: Config,
    pub pool: SqlitePool,
    pub queue: Arc<JobQueue>,
    pub router: Arc<StorageRouter>,
    pub registry: Arc<JobRegistry>,
}

/// Two local tiers (`hot`, `warm`) with `hot_then_replicate` placement.
pub async fn test_env() -> TestEnv {
    test_env_with(&["hot", "warm"], PlacementMode::HotThenReplicate, |_| {}).await
}

/// Build a test instance with named tiers and a placement mode. `customize`
/// runs before validation and can adjust watermarks, placement, etc.
pub async fn test_env_with(
    tier_names: &[&str],
    mode: PlacementMode,
    customize: impl FnOnce(&mut Config),
) -> TestEnv {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config::default();
    config.database.url = format!("sqlite://{}", dir.path().join("db.sqlite").display());
    config.database.max_connections = 4;
    config.storage.data_dir = dir.path().join("data");
    config.storage.tiers.clear();

    for (index, name) in tier_names.iter().enumerate() {
        config.storage.tiers.push(TierConfig {
            name: (*name).to_string(),
            backend: "local".to_string(),
            role: if index == 0 { "hot" } else { "warm" }.to_string(),
            priority: 10 * (index as i64 + 1),
            root: Some(dir.path().join(name)),
            ..TierConfig::default()
        });
    }

    let first = tier_names.first().copied().unwrap_or("hot");
    let last = tier_names.last().copied().unwrap_or("hot");
    let all = || {
        tier_names
            .iter()
            .map(|name| (*name).to_string())
            .collect::<Vec<_>>()
    };
    config.storage.placement.default = PlacementRule {
        write: match mode {
            PlacementMode::HotThenReplicate => vec![first.to_string()],
            PlacementMode::DirectToTier => vec![last.to_string()],
            PlacementMode::SimultaneousFanout => all(),
        },
        replicate: match mode {
            PlacementMode::HotThenReplicate => {
                all().into_iter().filter(|name| name != first).collect()
            }
            _ => Vec::new(),
        },
        mode,
        min_bytes: 0,
        quorum: None,
    };

    customize(&mut config);
    config.validate().expect("test config must be valid");

    std::fs::create_dir_all(&config.storage.data_dir).expect("data dir");
    let pool = db::connect(&config.database).await.expect("db connect");
    db::migrate(&pool).await.expect("migrate");
    db::ensure_instance_meta(&pool).await.expect("meta");

    let queue = Arc::new(JobQueue::new(
        pool.clone(),
        format!("test-{}", localwayback_core::ids::new_id()),
        Duration::from_secs(60),
    ));
    let router = Arc::new(
        StorageRouter::new(&config.storage, pool.clone(), Some(queue.clone()))
            .await
            .expect("router"),
    );

    let mut registry = JobRegistry::new();
    register_storage_jobs(&mut registry, router.clone());

    TestEnv {
        dir,
        config,
        pool,
        queue,
        router,
        registry: Arc::new(registry),
    }
}

impl TestEnv {
    pub async fn put_bytes(&self, data: &[u8], placement_key: &str) -> PlacementReceipt {
        let hash = blake3::hash(data).to_hex().to_string();
        self.router
            .put(
                Box::pin(std::io::Cursor::new(data.to_vec())),
                placement_key,
                Some(data.len() as u64),
                Some(&hash),
            )
            .await
            .expect("put")
    }

    /// Independent queue handle (used to simulate a second worker or a crash).
    pub fn new_queue(&self, owner: &str, lease: Duration) -> Arc<JobQueue> {
        Arc::new(JobQueue::new(self.pool.clone(), owner, lease))
    }
}

/// Deterministic pseudo-random bytes as a function of absolute offset.
pub fn pattern_byte(offset: u64, seed: u8) -> u8 {
    let mixed = offset
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add((seed as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9));
    (mixed >> 33) as u8
}

/// A streaming reader that never allocates the whole payload.
pub struct PatternReader {
    remaining: u64,
    offset: u64,
    seed: u8,
    chunk: usize,
    pub max_request: Arc<AtomicU64>,
    pub reads: Arc<AtomicU64>,
}

impl PatternReader {
    pub fn new(size: u64, seed: u8) -> Self {
        Self {
            remaining: size,
            offset: 0,
            seed,
            chunk: 64 * 1024,
            max_request: Arc::new(AtomicU64::new(0)),
            reads: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn with_chunk(mut self, chunk: usize) -> Self {
        self.chunk = chunk.max(1);
        self
    }

    /// Largest buffer the consumer asked us to fill.
    pub fn max_request(&self) -> u64 {
        self.max_request.load(Ordering::Relaxed)
    }

    pub fn reads(&self) -> u64 {
        self.reads.load(Ordering::Relaxed)
    }
}

impl AsyncRead for PatternReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.max_request
            .fetch_max(buf.remaining() as u64, Ordering::Relaxed);
        if self.remaining == 0 {
            return Poll::Ready(Ok(()));
        }
        let want = usize::try_from(self.remaining)
            .unwrap_or(usize::MAX)
            .min(buf.remaining())
            .min(self.chunk);
        if want == 0 {
            return Poll::Ready(Ok(()));
        }
        let start = self.offset;
        let unfilled = buf.initialize_unfilled_to(want);
        for (index, byte) in unfilled.iter_mut().enumerate() {
            *byte = pattern_byte(start + index as u64, self.seed);
        }
        buf.advance(want);
        self.offset = self.offset.saturating_add(want as u64);
        self.remaining = self.remaining.saturating_sub(want as u64);
        self.reads.fetch_add(1, Ordering::Relaxed);
        Poll::Ready(Ok(()))
    }
}

/// Hash a pattern without materialising it (for digest assertions).
pub fn pattern_digests(size: u64, seed: u8) -> Digests {
    let mut hasher = DualHasher::new();
    let mut buffer = vec![0u8; 64 * 1024];
    let mut offset = 0u64;
    while offset < size {
        let n = usize::try_from((size - offset).min(buffer.len() as u64)).unwrap_or(buffer.len());
        for (index, byte) in buffer[..n].iter_mut().enumerate() {
            *byte = pattern_byte(offset + index as u64, seed);
        }
        hasher.update(&buffer[..n]);
        offset += n as u64;
    }
    hasher.finish()
}

/// Drain a reader while hashing, reporting the largest delivered chunk and the
/// number of reads. Never buffers the whole stream.
pub async fn drain_counted(mut reader: BlobReader) -> (Digests, u64, u64) {
    use tokio::io::AsyncReadExt;
    let mut hasher = DualHasher::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut max_chunk = 0u64;
    let mut reads = 0u64;
    loop {
        let n = reader.read(&mut buffer).await.expect("read stream");
        if n == 0 {
            break;
        }
        max_chunk = max_chunk.max(n as u64);
        reads += 1;
        hasher.update(&buffer[..n]);
    }
    (hasher.finish(), max_chunk, reads)
}

/// Build a router over explicit backends (fault wrappers, observers).
pub async fn router_with_backends(
    config: &Config,
    pool: SqlitePool,
    queue: Arc<JobQueue>,
    backends: Vec<(String, Arc<dyn StorageBackend>)>,
) -> Arc<StorageRouter> {
    let enqueuer: Arc<dyn localwayback_core::jobs::JobEnqueuer> = queue;
    Arc::new(
        StorageRouter::with_backends(&config.storage, pool, Some(enqueuer), backends)
            .await
            .expect("router with backends"),
    )
}
