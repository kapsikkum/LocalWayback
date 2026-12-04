//! Fault-injecting backend wrapper used to exercise read failover, truncated
//! streams and interrupted uploads.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};

use async_trait::async_trait;
use tokio::io::{AsyncRead, ReadBuf};

use localwayback_storage::backend::{
    BackendCaps, BlobReader, ByteRange, ObjectMeta, ObjectStream, PutReceipt, StorageBackend,
};
use localwayback_storage::error::Result;

const DISABLED: u64 = u64::MAX;

#[derive(Debug, Default)]
pub struct FaultStats {
    pub read_bytes: AtomicU64,
    pub max_read_chunk: AtomicU64,
    pub put_bytes: AtomicU64,
    pub max_put_chunk: AtomicU64,
    pub read_failures: AtomicU64,
    pub put_failures: AtomicU64,
}

/// Wraps another backend and fails reads or writes after a byte offset.
pub struct FaultyBackend {
    inner: Arc<dyn StorageBackend>,
    name: String,
    fail_read_after: u64,
    fail_put_after: u64,
    stats: Arc<FaultStats>,
}

impl FaultyBackend {
    pub fn new(inner: Arc<dyn StorageBackend>) -> Arc<Self> {
        Arc::new(Self {
            name: format!("{}-faulty", inner.name()),
            inner,
            fail_read_after: DISABLED,
            fail_put_after: DISABLED,
            stats: Arc::new(FaultStats::default()),
        })
    }

    pub fn failing_reads(inner: Arc<dyn StorageBackend>, after_bytes: u64) -> Arc<Self> {
        Arc::new(Self {
            name: format!("{}-faulty", inner.name()),
            inner,
            fail_read_after: after_bytes,
            fail_put_after: DISABLED,
            stats: Arc::new(FaultStats::default()),
        })
    }

    pub fn failing_puts(inner: Arc<dyn StorageBackend>, after_bytes: u64) -> Arc<Self> {
        Arc::new(Self {
            name: format!("{}-faulty", inner.name()),
            inner,
            fail_read_after: DISABLED,
            fail_put_after: after_bytes,
            stats: Arc::new(FaultStats::default()),
        })
    }

    pub fn stats(&self) -> &Arc<FaultStats> {
        &self.stats
    }
}

struct FailingReader {
    inner: BlobReader,
    fail_at: u64,
    seen: u64,
    stats: Arc<FaultStats>,
    counting_reads: bool,
}

impl AsyncRead for FailingReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &poll {
            let filled = buf.filled().len().saturating_sub(before) as u64;
            if filled > 0 {
                if self.counting_reads {
                    self.stats.read_bytes.fetch_add(filled, Ordering::Relaxed);
                    self.stats
                        .max_read_chunk
                        .fetch_max(filled, Ordering::Relaxed);
                } else {
                    self.stats.put_bytes.fetch_add(filled, Ordering::Relaxed);
                    self.stats
                        .max_put_chunk
                        .fetch_max(filled, Ordering::Relaxed);
                }
                self.seen = self.seen.saturating_add(filled);
                if self.fail_at != DISABLED && self.seen > self.fail_at {
                    if self.counting_reads {
                        self.stats.read_failures.fetch_add(1, Ordering::Relaxed);
                    } else {
                        self.stats.put_failures.fetch_add(1, Ordering::Relaxed);
                    }
                    return Poll::Ready(Err(std::io::Error::other("injected mid-stream failure")));
                }
            }
        }
        poll
    }
}

#[async_trait]
impl StorageBackend for FaultyBackend {
    fn name(&self) -> &str {
        &self.name
    }

    fn caps(&self) -> BackendCaps {
        self.inner.caps()
    }

    async fn put_stream(
        &self,
        key: &str,
        reader: BlobReader,
        size_hint: Option<u64>,
    ) -> Result<PutReceipt> {
        let wrapped: BlobReader = Box::pin(FailingReader {
            inner: reader,
            fail_at: self.fail_put_after,
            seen: 0,
            stats: self.stats.clone(),
            counting_reads: false,
        });
        self.inner.put_stream(key, wrapped, size_hint).await
    }

    async fn get_stream(&self, key: &str, range: Option<ByteRange>) -> Result<BlobReader> {
        let reader = self.inner.get_stream(key, range).await?;
        Ok(Box::pin(FailingReader {
            inner: reader,
            fail_at: self.fail_read_after,
            seen: 0,
            stats: self.stats.clone(),
            counting_reads: true,
        }))
    }

    async fn head(&self, key: &str) -> Result<Option<ObjectMeta>> {
        self.inner.head(key).await
    }

    async fn delete(&self, key: &str) -> Result<()> {
        self.inner.delete(key).await
    }

    async fn list(&self, prefix: &str) -> Result<ObjectStream> {
        self.inner.list(prefix).await
    }

    async fn move_object(&self, from: &str, to: &str) -> Result<()> {
        self.inner.move_object(from, to).await
    }

    async fn used_bytes(&self) -> Result<Option<u64>> {
        self.inner.used_bytes().await
    }

    async fn probe(&self) -> Result<()> {
        // Probe the inner backend directly: the canary must not trip the
        // injected fault.
        self.inner.probe().await
    }
}

impl FaultyBackend {
    /// Convenience for tests that need to know the underlying object store.
    pub fn inner(&self) -> &Arc<dyn StorageBackend> {
        &self.inner
    }
}
