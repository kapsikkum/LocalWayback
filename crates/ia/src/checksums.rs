//! Streaming digests of downloaded files.
//!
//! IA publishes MD5, SHA-1 and CRC32 in item metadata. We compute all three
//! (plus BLAKE3 for dedupe and SHA-256 for interop) in one pass over the file.

use std::path::Path;

use md5::Md5;
use sha1::Sha1;
use sha2::{Digest, Sha256};

use crate::error::Result;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileDigests {
    pub size: u64,
    pub md5: String,
    pub sha1: String,
    pub sha256: String,
    pub blake3: String,
    pub crc32: String,
}

/// Digest one file without loading it into memory.
pub async fn digest_file(path: &Path) -> Result<FileDigests> {
    use tokio::io::AsyncReadExt;

    let mut file = tokio::fs::File::open(path).await?;
    let mut md5 = Md5::new();
    let mut sha1 = Sha1::new();
    let mut sha256 = Sha256::new();
    let mut blake3 = blake3::Hasher::new();
    let mut crc = crc32fast::Hasher::new();
    let mut size = 0u64;
    let mut buffer = vec![0u8; 256 * 1024];
    loop {
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        let chunk = &buffer[..read];
        md5.update(chunk);
        sha1.update(chunk);
        sha256.update(chunk);
        blake3.update(chunk);
        crc.update(chunk);
        size = size.saturating_add(read as u64);
    }
    Ok(FileDigests {
        size,
        md5: hex::encode(md5.finalize()),
        sha1: hex::encode(sha1.finalize()),
        sha256: hex::encode(sha256.finalize()),
        blake3: blake3.finalize().to_hex().to_string(),
        crc32: format!("{:08x}", crc.finalize()),
    })
}

/// One upstream fixity claim compared with what we received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub algorithm: &'static str,
    pub expected: String,
    pub actual: String,
    pub matched: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Verification {
    pub verdicts: Vec<Verdict>,
    /// `verified` (all published digests matched), `mismatch` (any differed),
    /// or `not_published` (IA published nothing we could check).
    pub state: &'static str,
}

impl Verification {
    pub fn mismatch(&self) -> bool {
        self.state == "mismatch"
    }
}

/// Compare the digests IA published for a file with ours. Only non-empty
/// claims are checked; CRC32 may be uppercase, MD5/SHA-1 are hex.
pub fn verify(
    published_md5: Option<&str>,
    published_sha1: Option<&str>,
    published_crc32: Option<&str>,
    actual: &FileDigests,
) -> Verification {
    let mut verdicts = Vec::new();
    let mut mismatch = false;

    for (algorithm, expected, actual) in [
        ("md5", published_md5, actual.md5.as_str()),
        ("sha1", published_sha1, actual.sha1.as_str()),
        ("crc32", published_crc32, actual.crc32.as_str()),
    ] {
        let Some(expected) = expected.map(str::trim).filter(|value| !value.is_empty()) else {
            continue;
        };
        let matched = expected.eq_ignore_ascii_case(actual);
        mismatch |= !matched;
        verdicts.push(Verdict {
            algorithm,
            expected: expected.to_ascii_lowercase(),
            actual: actual.to_string(),
            matched,
        });
    }

    let state = if mismatch {
        "mismatch"
    } else if verdicts.is_empty() {
        "not_published"
    } else {
        "verified"
    };
    Verification { verdicts, state }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_case_insensitively_and_flags_mismatches() {
        let actual = FileDigests {
            size: 3,
            md5: "a".repeat(32),
            sha1: "b".repeat(40),
            sha256: String::new(),
            blake3: String::new(),
            crc32: "deadbeef".to_string(),
        };
        let ok = verify(
            Some(&"A".repeat(32)),
            Some(&"B".repeat(40)),
            Some("DEADBEEF"),
            &actual,
        );
        assert_eq!(ok.state, "verified");

        let bad = verify(Some(&"0".repeat(32)), None, None, &actual);
        assert_eq!(bad.state, "mismatch");
        assert!(bad.mismatch());

        let none = verify(None, None, None, &actual);
        assert_eq!(none.state, "not_published");
    }
}
