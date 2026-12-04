//! Hashing and integrity helpers shared by backends and the router.

use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, ReadBuf};

use crate::backend::StorageBackend;
use crate::error::Result;
use crate::key::blob_key;

/// Digests produced in a single pass over a stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Digests {
    pub blake3_hex: String,
    pub sha256_hex: String,
    pub bytes: u64,
}

/// BLAKE3 + SHA-256 in one pass.
pub struct DualHasher {
    blake3: blake3::Hasher,
    sha256: sha2::Sha256,
    bytes: u64,
}

impl DualHasher {
    pub fn new() -> Self {
        Self {
            blake3: blake3::Hasher::new(),
            sha256: <sha2::Sha256 as sha2::Digest>::new(),
            bytes: 0,
        }
    }

    /// Bytes hashed so far.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn update(&mut self, data: &[u8]) {
        self.blake3.update(data);
        sha2::Digest::update(&mut self.sha256, data);
        self.bytes = self.bytes.saturating_add(data.len() as u64);
    }

    pub fn finish(self) -> Digests {
        Digests {
            blake3_hex: self.blake3.finalize().to_hex().to_string(),
            sha256_hex: hex::encode(sha2::Digest::finalize(self.sha256)),
            bytes: self.bytes,
        }
    }
}

impl Default for DualHasher {
    fn default() -> Self {
        Self::new()
    }
}

/// Adapter that hashes everything read through it.
pub struct HashingReader<R> {
    inner: R,
    hasher: DualHasher,
}

impl<R> HashingReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: DualHasher::new(),
        }
    }

    pub fn finish(self) -> Digests {
        self.hasher.finish()
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for HashingReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &poll {
            let filled = buf.filled();
            if filled.len() > before {
                self.hasher.update(&filled[before..]);
            }
        }
        poll
    }
}

/// Read a stream to EOF, hashing it, without buffering the whole object.
pub async fn hash_reader(mut reader: crate::backend::BlobReader) -> Result<Digests> {
    use tokio::io::AsyncReadExt;
    let mut hasher = DualHasher::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finish())
}

/// Verify a stored object against expected size and BLAKE3 digest.
pub async fn verify_object(
    backend: &dyn StorageBackend,
    key: &str,
    expected_size: u64,
    expected_blake3: &str,
) -> Result<bool> {
    let meta = backend.head(key).await?;
    let Some(meta) = meta else {
        return Ok(false);
    };
    if meta.size != expected_size {
        return Ok(false);
    }
    let reader = backend.get_stream(key, None).await?;
    let digests = hash_reader(reader).await?;
    Ok(digests.bytes == expected_size && digests.blake3_hex == expected_blake3)
}

/// Compute the content-addressed key for a digest.
pub fn key_for_hash(hash: &str) -> Result<String> {
    blob_key(hash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn hashing_reader_matches_direct_hashing() {
        let data = b"hello localwayback".repeat(1000);
        let mut reader = HashingReader::new(std::io::Cursor::new(data.clone()));
        let mut sink = Vec::new();
        reader.read_to_end(&mut sink).await.expect("read");
        let digests = reader.finish();
        assert_eq!(sink, data);
        assert_eq!(digests.bytes, data.len() as u64);

        let mut direct = DualHasher::new();
        direct.update(&data);
        let direct = direct.finish();
        assert_eq!(digests, direct);
    }

    #[test]
    fn blake3_and_sha256_are_correct() {
        let mut hasher = DualHasher::new();
        hasher.update(b"abc");
        let digests = hasher.finish();
        assert_eq!(
            digests.blake3_hex,
            blake3::hash(b"abc").to_hex().to_string()
        );
        assert_eq!(
            digests.sha256_hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
