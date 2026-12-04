//! S3-compatible backend via `object_store` (AWS S3, MinIO, Garage, R2, B2).
//!
//! Multipart uploads stream in 8 MiB parts, reads use HTTP ranges, and
//! retries/timeouts come from the tier configuration.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use object_store::aws::AmazonS3Builder;
use object_store::path::Path as ObjectPath;
use object_store::{
    ClientOptions, Error as ObjectError, GetOptions, GetRange, ObjectStore, ObjectStoreExt,
    PutPayload, RetryConfig,
};
use tokio::io::AsyncReadExt;
use tokio_util::io::StreamReader;

use crate::backend::{
    BackendCaps, BlobReader, ByteRange, LatencyClass, ObjectMeta, ObjectStream, PutReceipt,
    StorageBackend,
};
use crate::error::{Result, StorageError};
use crate::integrity::DualHasher;
use crate::key::{validate_key, validate_prefix};

const PART_SIZE: usize = 8 * 1024 * 1024;

pub struct S3Backend {
    name: String,
    store: Arc<dyn ObjectStore>,
}

impl S3Backend {
    /// Build a backend from tier configuration.
    pub fn from_config(tier: &localwayback_core::config::TierConfig) -> Result<Self> {
        let bucket = tier
            .bucket
            .as_deref()
            .ok_or_else(|| StorageError::Config(format!("tier {} has no bucket", tier.name)))?;

        let mut builder = AmazonS3Builder::new()
            .with_bucket_name(bucket)
            .with_region(tier.region.as_deref().unwrap_or("us-east-1"))
            .with_allow_http(tier.allow_http)
            .with_virtual_hosted_style_request(!tier.path_style)
            .with_retry(RetryConfig {
                max_retries: tier.max_retries.unwrap_or(4) as usize,
                retry_timeout: Duration::from_secs(120),
                ..RetryConfig::default()
            })
            .with_client_options(
                ClientOptions::new()
                    .with_timeout(tier.timeout())
                    .with_connect_timeout(Duration::from_secs(10)),
            );

        if let Some(endpoint) = tier.endpoint.as_deref() {
            builder = builder.with_endpoint(endpoint);
        }

        let access_key = tier
            .access_key
            .as_ref()
            .map(|secret| secret.expose().to_string())
            .or_else(|| std::env::var("AWS_ACCESS_KEY_ID").ok());
        let secret_key = tier
            .secret_key
            .as_ref()
            .map(|secret| secret.expose().to_string())
            .or_else(|| std::env::var("AWS_SECRET_ACCESS_KEY").ok());

        match (access_key, secret_key) {
            (Some(access), Some(secret)) => {
                builder = builder
                    .with_access_key_id(access)
                    .with_secret_access_key(secret);
            }
            (None, None) => {
                // Anonymous/public buckets are legitimate for read-only
                // mirrors; object_store allows this.
                builder = builder.with_skip_signature(true);
            }
            _ => {
                return Err(StorageError::Config(format!(
                    "tier {} has only one of access_key/secret_key configured",
                    tier.name
                )));
            }
        }

        let store = builder
            .build()
            .map_err(|err| StorageError::backend(&tier.name, format!("build S3 client: {err}")))?;

        Ok(Self {
            name: tier.name.clone(),
            store: Arc::new(store),
        })
    }

    fn path(key: &str) -> Result<ObjectPath> {
        validate_key(key)?;
        Ok(ObjectPath::from(key))
    }

    fn map_error(&self, err: ObjectError) -> StorageError {
        StorageError::backend(&self.name, err)
    }
}

#[async_trait]
impl StorageBackend for S3Backend {
    fn name(&self) -> &str {
        &self.name
    }

    fn caps(&self) -> BackendCaps {
        BackendCaps {
            range_read: true,
            atomic_rename: false,
            list: true,
            multipart: true,
            latency_class: LatencyClass::Cold,
        }
    }

    async fn put_stream(
        &self,
        key: &str,
        mut reader: BlobReader,
        size_hint: Option<u64>,
    ) -> Result<PutReceipt> {
        let path = Self::path(key)?;
        let mut upload = self
            .store
            .put_multipart(&path)
            .await
            .map_err(|err| self.map_error(err))?;

        let result = async {
            let mut hasher = DualHasher::new();
            let mut buffer = vec![0u8; PART_SIZE];
            let mut filled = 0usize;

            loop {
                let n = reader.read(&mut buffer[filled..]).await?;
                if n == 0 {
                    if filled > 0 {
                        let part = Bytes::copy_from_slice(&buffer[..filled]);
                        upload
                            .put_part(PutPayload::from(part))
                            .await
                            .map_err(|err| self.map_error(err))?;
                    }
                    break;
                }
                hasher.update(&buffer[filled..filled + n]);
                filled += n;

                if let Some(hint) = size_hint
                    && hasher.bytes() > hint
                {
                    return Err(StorageError::SizeMismatch {
                        key: key.to_string(),
                        expected: hint,
                        actual: hasher.bytes(),
                    });
                }

                if filled == PART_SIZE {
                    let part = Bytes::copy_from_slice(&buffer[..filled]);
                    upload
                        .put_part(PutPayload::from(part))
                        .await
                        .map_err(|err| self.map_error(err))?;
                    filled = 0;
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

            upload.complete().await.map_err(|err| self.map_error(err))?;

            Ok(PutReceipt {
                key: key.to_string(),
                bytes: digests.bytes,
                blake3: digests.blake3_hex,
                sha256: digests.sha256_hex,
            })
        }
        .await;

        if result.is_err() {
            let _ = upload.abort().await;
        }
        result
    }

    async fn get_stream(&self, key: &str, range: Option<ByteRange>) -> Result<BlobReader> {
        let path = Self::path(key)?;
        let options = GetOptions {
            range: range.map(|range| GetRange::Bounded(range.start..range.end)),
            ..GetOptions::default()
        };
        let result = match self.store.get_opts(&path, options).await {
            Ok(result) => result,
            Err(ObjectError::NotFound { .. }) => {
                return Err(StorageError::NotFound(key.to_string()));
            }
            Err(err) => return Err(self.map_error(err)),
        };
        let stream = result
            .into_stream()
            .map(|chunk| chunk.map_err(|err| std::io::Error::other(err.to_string())));
        Ok(Box::pin(StreamReader::new(stream)))
    }

    async fn head(&self, key: &str) -> Result<Option<ObjectMeta>> {
        let path = Self::path(key)?;
        match self.store.head(&path).await {
            Ok(meta) => Ok(Some(ObjectMeta {
                key: key.to_string(),
                size: meta.size,
                modified_at: Some(meta.last_modified.timestamp_millis()),
            })),
            Err(ObjectError::NotFound { .. }) => Ok(None),
            Err(err) => Err(self.map_error(err)),
        }
    }

    async fn delete(&self, key: &str) -> Result<()> {
        let path = Self::path(key)?;
        match self.store.delete(&path).await {
            Ok(()) => Ok(()),
            Err(ObjectError::NotFound { .. }) => Ok(()),
            Err(err) => Err(self.map_error(err)),
        }
    }

    async fn list(&self, prefix: &str) -> Result<ObjectStream> {
        validate_prefix(prefix)?;
        let prefix_path = if prefix.is_empty() {
            None
        } else {
            Some(ObjectPath::from(prefix))
        };
        let name = self.name.clone();
        let stream = self.store.list(prefix_path.as_ref()).map(move |item| {
            item.map(|meta| ObjectMeta {
                key: meta.location.to_string(),
                size: meta.size,
                modified_at: Some(meta.last_modified.timestamp_millis()),
            })
            .map_err(|err| StorageError::backend(&name, err))
        });
        Ok(Box::pin(stream))
    }

    async fn move_object(&self, from: &str, to: &str) -> Result<()> {
        if from == to {
            return Ok(());
        }
        let from_path = Self::path(from)?;
        let to_path = Self::path(to)?;
        // The caller may be moving a freshly written staging object. If it is
        // gone, surface not-found instead of silently succeeding.
        self.store
            .copy(&from_path, &to_path)
            .await
            .map_err(|err| self.map_error(err))?;
        match self.store.delete(&from_path).await {
            Ok(()) => Ok(()),
            Err(ObjectError::NotFound { .. }) => Ok(()),
            Err(err) => Err(self.map_error(err)),
        }
    }

    async fn used_bytes(&self) -> Result<Option<u64>> {
        // Listing the whole bucket on every readiness check is too expensive.
        Ok(None)
    }
}
