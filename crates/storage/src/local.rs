//! Local filesystem backend (NVMe, HDD, OS-mounted NAS).
//!
//! Writes go to `<root>/tmp/<ulid>.part`, are hashed while streaming, synced,
//! then atomically renamed into the sharded layout and the destination
//! directory is fsynced. Reads reject symlinks and never leave the tier root.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom};
use tokio_stream::wrappers::ReceiverStream;
use tracing::debug;

use crate::backend::{
    BackendCaps, BlobReader, ByteRange, LatencyClass, ObjectMeta, ObjectStream, PutReceipt,
    StorageBackend,
};
use crate::error::{Result, StorageError};
use crate::integrity::DualHasher;
use crate::key::{staging_key, validate_key, validate_prefix};

const COPY_CHUNK: usize = 64 * 1024;

/// Filesystem-backed tier.
pub struct LocalFsBackend {
    name: String,
    root: PathBuf,
    tmp_dir: PathBuf,
}

impl LocalFsBackend {
    /// Create the tier root and its staging directory.
    pub fn new(name: impl Into<String>, root: &Path) -> Result<Self> {
        let name = name.into();
        create_dir_all_mode(root, 0o755)
            .map_err(|err| StorageError::backend(&name, format!("create root: {err}")))?;
        let root = std::fs::canonicalize(root).map_err(|err| {
            StorageError::backend(
                &name,
                format!("canonicalize root {}: {err}", root.display()),
            )
        })?;

        let tmp_dir = root.join("tmp");
        create_dir_all_mode(&tmp_dir, 0o700)
            .map_err(|err| StorageError::backend(&name, format!("create tmp dir: {err}")))?;
        create_dir_all_mode(&root.join("trash"), 0o700)
            .map_err(|err| StorageError::backend(&name, format!("create trash dir: {err}")))?;

        Ok(Self {
            name,
            root,
            tmp_dir,
        })
    }

    /// Canonical tier root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Path helper: `<root>/blobs/aa/bb/hash`-style key.
    fn path_for(&self, key: &str) -> Result<PathBuf> {
        validate_key(key)?;
        Ok(self.root.join(key))
    }

    /// Prepare the destination for a write, creating parent directories and
    /// refusing any resolved path outside the tier root.
    async fn prepare_write_target(&self, key: &str) -> Result<PathBuf> {
        let path = self.path_for(key)?;
        let Some(parent) = path.parent() else {
            return Err(StorageError::InvalidKey(format!(
                "key {key:?} has no parent"
            )));
        };
        let parent = parent.to_path_buf();
        let canonical_parent = tokio::task::spawn_blocking(move || {
            create_dir_all_mode(&parent, 0o755)?;
            std::fs::canonicalize(&parent)
        })
        .await
        .map_err(|err| StorageError::Join(err.to_string()))?
        .map_err(|err| StorageError::backend(&self.name, format!("create shard dir: {err}")))?;

        if !canonical_parent.starts_with(&self.root) {
            return Err(StorageError::InvalidKey(format!(
                "key {key:?} resolves outside the tier root through a symlink"
            )));
        }

        let Some(name) = path.file_name() else {
            return Err(StorageError::InvalidKey(format!(
                "key {key:?} has no file name"
            )));
        };
        Ok(canonical_parent.join(name))
    }

    /// Resolve an existing object. Rejects symlinks and paths that escape the
    /// tier root after canonicalisation.
    async fn resolve_existing(&self, key: &str) -> Result<Option<PathBuf>> {
        let path = self.path_for(key)?;
        let symlink_meta = match tokio::fs::symlink_metadata(&path).await {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        if symlink_meta.file_type().is_symlink() {
            return Err(StorageError::InvalidKey(format!(
                "key {key:?} is a symlink"
            )));
        }
        if !symlink_meta.is_file() {
            return Err(StorageError::InvalidKey(format!(
                "key {key:?} is not a regular file"
            )));
        }

        let canonical = tokio::fs::canonicalize(&path).await?;
        if !canonical.starts_with(&self.root) {
            return Err(StorageError::InvalidKey(format!(
                "key {key:?} resolves outside the tier root"
            )));
        }
        Ok(Some(canonical))
    }

    async fn fsync_dir(&self, dir: &Path) -> Result<()> {
        let dir = dir.to_path_buf();
        tokio::task::spawn_blocking(move || -> io::Result<()> {
            let handle = std::fs::File::open(&dir)?;
            handle.sync_all()
        })
        .await
        .map_err(|err| StorageError::Join(err.to_string()))??;
        Ok(())
    }

    /// Copy + remove fallback for cross-device renames.
    async fn copy_and_remove(&self, from: &Path, to: &Path) -> Result<()> {
        let mut source = tokio::fs::File::open(from).await?;
        let mut target = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(to)
            .await?;
        let mut buf = vec![0u8; COPY_CHUNK];
        loop {
            let n = source.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            target.write_all(&buf[..n]).await?;
        }
        target.flush().await?;
        target.sync_all().await?;
        drop(target);
        tokio::fs::remove_file(from).await?;
        Ok(())
    }
}

#[async_trait]
impl StorageBackend for LocalFsBackend {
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
        let target = self.prepare_write_target(key).await?;
        let temp_path = self.tmp_dir.join(format!("{}.part", ulid::Ulid::new()));

        let result = async {
            let std_file = tokio::task::spawn_blocking({
                let path = temp_path.clone();
                move || create_private_file(&path)
            })
            .await
            .map_err(|err| StorageError::Join(err.to_string()))?
            .map_err(|err| StorageError::backend(&self.name, format!("create temp file: {err}")))?;

            let mut file = tokio::fs::File::from_std(std_file);
            let mut hasher = DualHasher::new();
            let mut buf = vec![0u8; COPY_CHUNK];

            loop {
                let n = reader.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                if let Some(hint) = size_hint
                    && hasher.bytes() > hint
                {
                    return Err(StorageError::SizeMismatch {
                        key: key.to_string(),
                        expected: hint,
                        actual: hasher.bytes(),
                    });
                }
                file.write_all(&buf[..n]).await?;
            }

            file.flush().await?;
            file.sync_all().await?;
            drop(file);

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

            match tokio::fs::rename(&temp_path, &target).await {
                Ok(()) => {}
                Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
                    debug!(key, "cross-device rename; falling back to copy");
                    self.copy_and_remove(&temp_path, &target).await?;
                }
                Err(err) => {
                    return Err(StorageError::backend(
                        &self.name,
                        format!("rename into place: {err}"),
                    ));
                }
            }

            if let Some(parent) = target.parent() {
                self.fsync_dir(parent).await?;
            }

            Ok(PutReceipt {
                key: key.to_string(),
                bytes: digests.bytes,
                blake3: digests.blake3_hex,
                sha256: digests.sha256_hex,
            })
        }
        .await;

        if result.is_err() {
            let _ = tokio::fs::remove_file(&temp_path).await;
        }
        result
    }

    async fn get_stream(&self, key: &str, range: Option<ByteRange>) -> Result<BlobReader> {
        let Some(path) = self.resolve_existing(key).await? else {
            return Err(StorageError::NotFound(key.to_string()));
        };

        let std_file = tokio::task::spawn_blocking(move || open_read_nofollow(&path))
            .await
            .map_err(|err| StorageError::Join(err.to_string()))?
            .map_err(|err| StorageError::backend(&self.name, format!("open: {err}")))?;
        let mut file = tokio::fs::File::from_std(std_file);
        let size = file.metadata().await?.len();

        let (start, len) = match range {
            None => (0, size),
            Some(range) => {
                if range.start >= size {
                    return Err(StorageError::InvalidRange(format!(
                        "range start {} is at or past object size {size}",
                        range.start
                    )));
                }
                if range.end > size {
                    return Err(StorageError::InvalidRange(format!(
                        "range end {} is past object size {size}",
                        range.end
                    )));
                }
                (range.start, range.len())
            }
        };

        if len == 0 {
            return Ok(Box::pin(tokio::io::empty()));
        }

        if start > 0 {
            file.seek(SeekFrom::Start(start)).await?;
        }
        Ok(Box::pin(file.take(len)))
    }

    async fn head(&self, key: &str) -> Result<Option<ObjectMeta>> {
        let Some(path) = self.resolve_existing(key).await? else {
            return Ok(None);
        };
        let meta = tokio::fs::metadata(&path).await?;
        Ok(Some(ObjectMeta {
            key: key.to_string(),
            size: meta.len(),
            modified_at: meta.modified().ok().and_then(system_time_ms),
        }))
    }

    async fn delete(&self, key: &str) -> Result<()> {
        let Some(path) = self.resolve_existing(key).await? else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            let parent = parent.to_path_buf();
            tokio::fs::remove_file(&path).await?;
            self.fsync_dir(&parent).await?;
        }
        Ok(())
    }

    async fn list(&self, prefix: &str) -> Result<ObjectStream> {
        validate_prefix(prefix)?;
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<ObjectMeta>>(64);
        let root = self.root.clone();
        let prefix = prefix.to_string();

        tokio::task::spawn_blocking(move || {
            let start = match prefix.rsplit_once('/') {
                Some((dir, _)) => root.join(dir),
                None if prefix.is_empty() => root.clone(),
                None => root.clone(),
            };

            let mut stack = vec![start];
            while let Some(dir) = stack.pop() {
                let read_dir = match std::fs::read_dir(&dir) {
                    Ok(iter) => iter,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                    Err(err) => {
                        let _ = tx.blocking_send(Err(StorageError::backend(
                            "local",
                            format!("list {}: {err}", dir.display()),
                        )));
                        return;
                    }
                };

                for entry in read_dir {
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(err) => {
                            let _ = tx.blocking_send(Err(StorageError::backend(
                                "local",
                                format!("list entry: {err}"),
                            )));
                            continue;
                        }
                    };
                    let path = entry.path();
                    let meta = match entry.metadata() {
                        Ok(meta) => meta,
                        Err(_) => continue,
                    };
                    if meta.file_type().is_symlink() {
                        continue;
                    }
                    if meta.is_dir() {
                        stack.push(path);
                        continue;
                    }
                    if !meta.is_file() {
                        continue;
                    }
                    let Ok(relative) = path.strip_prefix(&root) else {
                        continue;
                    };
                    let key = relative.to_string_lossy().replace('\\', "/");
                    if key.starts_with(&prefix)
                        && tx
                            .blocking_send(Ok(ObjectMeta {
                                key,
                                size: meta.len(),
                                modified_at: meta.modified().ok().and_then(system_time_ms),
                            }))
                            .is_err()
                    {
                        return;
                    }
                }
            }
        });

        Ok(Box::pin(ReceiverStream::new(rx)))
    }

    async fn move_object(&self, from: &str, to: &str) -> Result<()> {
        if from == to {
            return Ok(());
        }
        let Some(source) = self.resolve_existing(from).await? else {
            return Err(StorageError::NotFound(from.to_string()));
        };
        let target = self.prepare_write_target(to).await?;

        match tokio::fs::rename(&source, &target).await {
            Ok(()) => {}
            Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
                self.copy_and_remove(&source, &target).await?;
            }
            Err(err) => {
                return Err(StorageError::backend(
                    &self.name,
                    format!("move {from} -> {to}: {err}"),
                ));
            }
        }

        if let Some(parent) = target.parent() {
            self.fsync_dir(parent).await?;
        }
        if let Some(parent) = source.parent() {
            self.fsync_dir(parent).await?;
        }
        Ok(())
    }

    async fn used_bytes(&self) -> Result<Option<u64>> {
        let root = self.root.join("blobs");
        let total = tokio::task::spawn_blocking(move || -> io::Result<u64> {
            let mut total = 0u64;
            let mut stack = vec![root];
            while let Some(dir) = stack.pop() {
                let read_dir = match std::fs::read_dir(&dir) {
                    Ok(iter) => iter,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                    Err(err) => return Err(err),
                };
                for entry in read_dir {
                    let entry = entry?;
                    let meta = entry.metadata()?;
                    if meta.file_type().is_symlink() {
                        continue;
                    }
                    if meta.is_dir() {
                        stack.push(entry.path());
                    } else if meta.is_file() {
                        total = total.saturating_add(meta.len());
                    }
                }
            }
            Ok(total)
        })
        .await
        .map_err(|err| StorageError::Join(err.to_string()))?
        .map_err(|err| StorageError::backend(&self.name, format!("measure usage: {err}")))?;
        Ok(Some(total))
    }
}

/// Convenience for callers that already know a staging key.
pub fn new_staging_key() -> String {
    staging_key()
}

fn system_time_ms(time: SystemTime) -> Option<i64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
}

fn create_dir_all_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(mode)
            .create(path)
    }
    #[cfg(not(unix))]
    {
        let _ = mode;
        std::fs::create_dir_all(path)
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

fn open_read_nofollow(path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn path_traversal_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let backend = LocalFsBackend::new("local", dir.path()).expect("backend");
        for key in ["../evil", "/etc/passwd", "a/../../evil", "a//b"] {
            let result = backend
                .put_stream(key, Box::pin(std::io::Cursor::new(b"x".to_vec())), Some(1))
                .await;
            assert!(result.is_err(), "accepted {key:?}");
            assert!(!dir.path().join("evil").exists());
        }
        assert!(!std::path::Path::new("/etc/passwd.lw-test").exists());
    }

    #[tokio::test]
    async fn symlinked_shard_directory_is_rejected() {
        let root = tempfile::tempdir().expect("root");
        let outside = tempfile::tempdir().expect("outside");
        let backend = LocalFsBackend::new("local", root.path()).expect("backend");

        std::fs::create_dir_all(root.path().join("blobs")).expect("blobs");
        std::os::unix::fs::symlink(outside.path(), root.path().join("blobs/aa")).expect("symlink");

        let key = "blobs/aa/bb/deadbeef";
        let result = backend
            .put_stream(
                key,
                Box::pin(std::io::Cursor::new(b"payload".to_vec())),
                Some(7),
            )
            .await;
        assert!(result.is_err(), "wrote through a symlinked shard");
        assert!(!outside.path().join("bb/deadbeef").exists());
    }

    #[tokio::test]
    async fn symlinked_object_is_rejected_on_read() {
        let root = tempfile::tempdir().expect("root");
        let outside = tempfile::tempdir().expect("outside");
        let secret = outside.path().join("secret");
        std::fs::write(&secret, b"do not serve").expect("secret");
        let backend = LocalFsBackend::new("local", root.path()).expect("backend");
        std::fs::create_dir_all(root.path().join("blobs/aa/bb")).expect("dirs");
        std::os::unix::fs::symlink(&secret, root.path().join("blobs/aa/bb/x")).expect("symlink");

        let err = backend
            .get_stream("blobs/aa/bb/x", None)
            .await
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(err.contains("symlink"), "{err}");
        assert!(backend.head("blobs/aa/bb/x").await.is_err());
    }

    #[tokio::test]
    async fn round_trip_and_ranges() {
        let dir = tempfile::tempdir().expect("tempdir");
        let backend = LocalFsBackend::new("local", dir.path()).expect("backend");
        let data = b"0123456789abcdef".to_vec();
        let receipt = backend
            .put_stream(
                "blobs/ab/cd/object",
                Box::pin(std::io::Cursor::new(data.clone())),
                Some(data.len() as u64),
            )
            .await
            .expect("put");
        assert_eq!(receipt.bytes, 16);
        assert_eq!(receipt.blake3, blake3::hash(&data).to_hex().to_string());

        let mut reader = backend
            .get_stream(
                "blobs/ab/cd/object",
                Some(ByteRange::new(4, 8).expect("range")),
            )
            .await
            .expect("get");
        let mut out = Vec::new();
        reader.read_to_end(&mut out).await.expect("read");
        assert_eq!(out, b"4567");

        assert!(
            backend
                .get_stream(
                    "blobs/ab/cd/object",
                    Some(ByteRange::new(10, 20).expect("range"))
                )
                .await
                .is_err()
        );

        let meta = backend
            .head("blobs/ab/cd/object")
            .await
            .expect("head")
            .expect("exists");
        assert_eq!(meta.size, 16);
        assert!(meta.modified_at.is_some());
    }
}
