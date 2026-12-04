//! `StorageBackend` trait and shared types.

use std::fmt;
use std::pin::Pin;

use async_trait::async_trait;
use futures::Stream;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::error::{Result, StorageError};

/// A streaming reader. Whole blobs are never collected into a `Vec<u8>`.
pub type BlobReader = Pin<Box<dyn AsyncRead + Send>>;

/// A stream of object metadata from `list`.
pub type ObjectStream = Pin<Box<dyn Stream<Item = Result<ObjectMeta>> + Send>>;

/// Half-open byte range: `start..end`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
}

impl ByteRange {
    pub fn new(start: u64, end: u64) -> Result<Self> {
        if start >= end {
            return Err(StorageError::InvalidRange(format!(
                "range start {start} must be below end {end}"
            )));
        }
        Ok(Self { start, end })
    }

    pub fn len(self) -> u64 {
        self.end.saturating_sub(self.start)
    }

    pub fn is_empty(self) -> bool {
        self.end <= self.start
    }
}

impl fmt::Display for ByteRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "bytes={}-{}", self.start, self.end.saturating_sub(1))
    }
}

/// Performance/consistency characteristics advertised by a backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackendCaps {
    pub range_read: bool,
    pub atomic_rename: bool,
    pub list: bool,
    pub multipart: bool,
    pub latency_class: LatencyClass,
}

impl Default for BackendCaps {
    fn default() -> Self {
        Self {
            range_read: true,
            atomic_rename: false,
            list: false,
            multipart: false,
            latency_class: LatencyClass::Warm,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LatencyClass {
    Hot,
    Warm,
    Cold,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectMeta {
    pub key: String,
    pub size: u64,
    pub modified_at: Option<i64>,
}

/// Result of a streaming put, with digests computed in the same pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PutReceipt {
    pub key: String,
    pub bytes: u64,
    pub blake3: String,
    pub sha256: String,
}

/// A content-addressed storage tier.
#[async_trait]
pub trait StorageBackend: Send + Sync {
    fn name(&self) -> &str;
    fn caps(&self) -> BackendCaps;

    /// Stream an object into the backend, hashing BLAKE3 and SHA-256 in one
    /// pass. Returns both digests and the byte count.
    async fn put_stream(
        &self,
        key: &str,
        reader: BlobReader,
        size_hint: Option<u64>,
    ) -> Result<PutReceipt>;

    async fn get_stream(&self, key: &str, range: Option<ByteRange>) -> Result<BlobReader>;

    async fn head(&self, key: &str) -> Result<Option<ObjectMeta>>;

    async fn delete(&self, key: &str) -> Result<()>;

    async fn list(&self, prefix: &str) -> Result<ObjectStream>;

    /// Move an object within the backend. Must be atomic where the backend
    /// advertises [`BackendCaps::atomic_rename`]; otherwise it is copy +
    /// delete. Used to finalise a hashed staging object.
    async fn move_object(&self, from: &str, to: &str) -> Result<()>;

    /// Total bytes used, when cheaply knowable.
    async fn used_bytes(&self) -> Result<Option<u64>> {
        Ok(None)
    }

    /// Canary write/read/delete. The default implementation exercises the
    /// full data path and is adequate for every backend.
    async fn probe(&self) -> Result<()> {
        let key = crate::key::canary_key();
        let body = b"localwayback canary".to_vec();
        let expected = body.clone();
        let receipt = self
            .put_stream(
                &key,
                Box::pin(std::io::Cursor::new(body)),
                Some(expected.len() as u64),
            )
            .await?;

        let read_result = async {
            let mut reader = self.get_stream(&key, None).await?;
            let mut buf = Vec::with_capacity(expected.len());
            reader.read_to_end(&mut buf).await?;
            if buf != expected {
                return Err(StorageError::Backend {
                    backend: self.name().to_string(),
                    message: format!("canary read back {} mismatched bytes", buf.len()),
                });
            }
            Ok(())
        }
        .await;

        let _ = self.delete(&key).await;
        read_result?;
        if receipt.bytes != expected.len() as u64 {
            return Err(StorageError::SizeMismatch {
                key,
                expected: expected.len() as u64,
                actual: receipt.bytes,
            });
        }
        Ok(())
    }
}
