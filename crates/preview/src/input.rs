//! Streaming blob input and the bounded staging file shared by previewers.

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use tempfile::TempDir;
use tokio::io::{AsyncRead, ReadBuf};

/// Async byte source handed to [`crate::PreviewService::render`].
///
/// The server builds one from a storage backend stream, a file, or a test
/// fixture. It is only ever read once, and never buffered whole.
pub struct BlobReader {
    inner: Pin<Box<dyn AsyncRead + Send>>,
}

impl BlobReader {
    /// Wrap an async reader.
    pub fn new<R>(reader: R) -> Self
    where
        R: AsyncRead + Send + 'static,
    {
        Self {
            inner: Box::pin(reader),
        }
    }

    /// Wrap a file.
    pub async fn from_file(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let file = tokio::fs::File::open(path).await?;
        Ok(Self::new(file))
    }
}

impl AsyncRead for BlobReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.inner.as_mut().poll_read(cx, buf)
    }
}

impl std::fmt::Debug for BlobReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BlobReader(..)")
    }
}

/// Owns the temporary directory. `StagedInput` and the service both hold an
/// `Arc`, so outputs survive until the service has committed them to the cache.
#[derive(Debug)]
pub(crate) struct TempKeeper {
    _dir: TempDir,
}

impl TempKeeper {
    pub(crate) fn new(dir: TempDir) -> Self {
        Self { _dir: dir }
    }
}

/// A blob spooled once to a bounded temporary file, plus a private work
/// directory for previewer outputs. Removed on drop (once the service is done
/// committing records).
#[derive(Debug)]
pub struct StagedInput {
    path: PathBuf,
    work_dir: PathBuf,
    size: u64,
    blob_hash: String,
    mime: String,
    media_kind: String,
    filename: Option<String>,
    keeper: Arc<TempKeeper>,
}

impl StagedInput {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        path: PathBuf,
        work_dir: PathBuf,
        size: u64,
        blob_hash: String,
        mime: String,
        media_kind: String,
        filename: Option<String>,
        keeper: Arc<TempKeeper>,
    ) -> Self {
        Self {
            path,
            work_dir,
            size,
            blob_hash,
            mime,
            media_kind,
            filename,
            keeper,
        }
    }

    /// Path of the staged blob.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Scratch directory that previewers may write into. It is on the same
    /// filesystem as the derivative cache, so commits are atomic renames.
    pub fn work_dir(&self) -> &Path {
        &self.work_dir
    }

    /// Staged byte count.
    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn blob_hash(&self) -> &str {
        &self.blob_hash
    }

    pub fn mime(&self) -> &str {
        &self.mime
    }

    pub fn media_kind(&self) -> &str {
        &self.media_kind
    }

    pub fn filename(&self) -> Option<&str> {
        self.filename.as_deref()
    }

    /// Lower-case file extension of the requested filename, if any.
    pub fn extension(&self) -> Option<String> {
        self.filename.as_deref().and_then(|name| {
            Path::new(name)
                .extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| ext.to_ascii_lowercase())
        })
    }

    pub(crate) fn keeper(&self) -> Arc<TempKeeper> {
        Arc::clone(&self.keeper)
    }
}
