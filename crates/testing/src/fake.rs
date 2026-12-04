//! In-memory backend for tests. It stores whole objects as `Vec<u8>`; this is
//! deliberate and confined to the testing crate.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use tokio::io::AsyncReadExt;

use localwayback_storage::backend::{
    BackendCaps, BlobReader, ByteRange, LatencyClass, ObjectMeta, ObjectStream, PutReceipt,
    StorageBackend,
};
use localwayback_storage::error::{Result, StorageError};
use localwayback_storage::integrity::DualHasher;
use localwayback_storage::key::{validate_key, validate_prefix};

#[derive(Default)]
pub struct InMemoryBackend {
    name: String,
    objects: Mutex<HashMap<String, Vec<u8>>>,
    chunk: usize,
}

impl InMemoryBackend {
    pub fn new(name: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            name: name.into(),
            objects: Mutex::new(HashMap::new()),
            chunk: 64 * 1024,
        })
    }

    pub fn len(&self) -> usize {
        self.objects.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn contains(&self, key: &str) -> bool {
        self.objects.lock().contains_key(key)
    }
}

#[async_trait]
impl StorageBackend for InMemoryBackend {
    fn name(&self) -> &str {
        &self.name
    }

    fn caps(&self) -> BackendCaps {
        BackendCaps {
            range_read: true,
            atomic_rename: true,
            list: true,
            multipart: false,
            latency_class: LatencyClass::Hot,
        }
    }

    async fn put_stream(
        &self,
        key: &str,
        mut reader: BlobReader,
        size_hint: Option<u64>,
    ) -> Result<PutReceipt> {
        validate_key(key)?;
        let mut data = Vec::new();
        let mut hasher = DualHasher::new();
        let mut buffer = vec![0u8; self.chunk];
        loop {
            let n = reader.read(&mut buffer).await?;
            if n == 0 {
                break;
            }
            hasher.update(&buffer[..n]);
            data.extend_from_slice(&buffer[..n]);
            if let Some(hint) = size_hint
                && data.len() as u64 > hint
            {
                return Err(StorageError::SizeMismatch {
                    key: key.to_string(),
                    expected: hint,
                    actual: data.len() as u64,
                });
            }
        }
        let digests = hasher.finish();
        if let Some(hint) = size_hint
            && digests.bytes != hint
        {
            return Err(StorageError::SizeMismatch {
                key: key.to_string(),
                expected: hint,
                actual: digests.bytes,
            });
        }
        self.objects.lock().insert(key.to_string(), data);
        Ok(PutReceipt {
            key: key.to_string(),
            bytes: digests.bytes,
            blake3: digests.blake3_hex,
            sha256: digests.sha256_hex,
        })
    }

    async fn get_stream(&self, key: &str, range: Option<ByteRange>) -> Result<BlobReader> {
        validate_key(key)?;
        let data = self
            .objects
            .lock()
            .get(key)
            .cloned()
            .ok_or_else(|| StorageError::NotFound(key.to_string()))?;
        let size = data.len() as u64;
        let (start, len) = match range {
            None => (0, size),
            Some(range) => {
                if range.start >= size {
                    return Err(StorageError::InvalidRange(format!(
                        "start {} past size {size}",
                        range.start
                    )));
                }
                if range.end > size {
                    return Err(StorageError::InvalidRange(format!(
                        "end {} past size {size}",
                        range.end
                    )));
                }
                (range.start, range.len())
            }
        };
        let slice = data[start as usize..(start + len) as usize].to_vec();
        let mut cursor = std::io::Cursor::new(slice);
        cursor.set_position(0);
        Ok(Box::pin(cursor))
    }

    async fn head(&self, key: &str) -> Result<Option<ObjectMeta>> {
        validate_key(key)?;
        let objects = self.objects.lock();
        Ok(objects.get(key).map(|data| ObjectMeta {
            key: key.to_string(),
            size: data.len() as u64,
            modified_at: Some(0),
        }))
    }

    async fn delete(&self, key: &str) -> Result<()> {
        validate_key(key)?;
        self.objects.lock().remove(key);
        Ok(())
    }

    async fn list(&self, prefix: &str) -> Result<ObjectStream> {
        validate_prefix(prefix)?;
        let prefix = prefix.to_string();
        let mut entries: Vec<ObjectMeta> = self
            .objects
            .lock()
            .iter()
            .filter(|(key, _)| key.starts_with(&prefix))
            .map(|(key, data)| ObjectMeta {
                key: key.clone(),
                size: data.len() as u64,
                modified_at: Some(0),
            })
            .collect();
        entries.sort_by(|a, b| a.key.cmp(&b.key));
        let stream = futures::stream::iter(entries.into_iter().map(Ok));
        Ok(Box::pin(stream))
    }

    async fn move_object(&self, from: &str, to: &str) -> Result<()> {
        validate_key(from)?;
        validate_key(to)?;
        let mut objects = self.objects.lock();
        let data = objects
            .remove(from)
            .ok_or_else(|| StorageError::NotFound(from.to_string()))?;
        objects.insert(to.to_string(), data);
        Ok(())
    }

    async fn used_bytes(&self) -> Result<Option<u64>> {
        let total: u64 = self
            .objects
            .lock()
            .values()
            .map(|data| data.len() as u64)
            .sum();
        Ok(Some(total))
    }
}

/// Small helper to build a reader from bytes.
pub fn reader_from_bytes(data: Vec<u8>) -> BlobReader {
    Box::pin(std::io::Cursor::new(data))
}

/// Small helper to read a whole (test-sized) object.
pub async fn read_to_vec(mut reader: BlobReader) -> Vec<u8> {
    let mut out = Vec::new();
    reader.read_to_end(&mut out).await.expect("read");
    out
}

/// Read a range into a Vec.
pub async fn read_range(backend: &dyn StorageBackend, key: &str, start: u64, end: u64) -> Vec<u8> {
    let range = ByteRange::new(start, end).expect("range");
    let reader = backend.get_stream(key, Some(range)).await.expect("get");
    read_to_vec(reader).await
}
