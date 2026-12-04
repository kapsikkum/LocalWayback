//! Key validation and content-addressed key derivation.
//!
//! All keys are relative POSIX paths below the tier root. Validation happens
//! before any filesystem or network call so a hostile key can never traverse
//! out of a tier.

use crate::error::{Result, StorageError};

const MAX_KEY_LEN: usize = 1024;
const MAX_COMPONENT_LEN: usize = 255;

/// Validate a backend key.
pub fn validate_key(key: &str) -> Result<()> {
    if key.is_empty() {
        return Err(StorageError::InvalidKey("key is empty".to_string()));
    }
    if key.len() > MAX_KEY_LEN {
        return Err(StorageError::InvalidKey(format!(
            "key is longer than {MAX_KEY_LEN} bytes"
        )));
    }
    if key.starts_with('/') {
        return Err(StorageError::InvalidKey(format!(
            "key {key:?} must be relative"
        )));
    }
    if key.contains('\\') {
        return Err(StorageError::InvalidKey(format!(
            "key {key:?} contains a backslash"
        )));
    }
    if key.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(StorageError::InvalidKey(
            "key contains a NUL or control character".to_string(),
        ));
    }

    for component in key.split('/') {
        if component.is_empty() {
            return Err(StorageError::InvalidKey(format!(
                "key {key:?} contains an empty path component"
            )));
        }
        if component == "." || component == ".." {
            return Err(StorageError::InvalidKey(format!(
                "key {key:?} contains a traversal component"
            )));
        }
        if component.len() > MAX_COMPONENT_LEN {
            return Err(StorageError::InvalidKey(format!(
                "key {key:?} has a path component longer than {MAX_COMPONENT_LEN} bytes"
            )));
        }
    }
    Ok(())
}

/// Validate a list prefix: empty means "everything".
pub fn validate_prefix(prefix: &str) -> Result<()> {
    if prefix.is_empty() {
        return Ok(());
    }
    let trimmed = prefix.strip_suffix('/').unwrap_or(prefix);
    if trimmed.is_empty() {
        return Ok(());
    }
    validate_key(trimmed)
}

/// Content-addressed key: `blobs/<aa>/<bb>/<blake3>`.
pub fn blob_key(blake3_hex: &str) -> Result<String> {
    let hash = blake3_hex.trim();
    if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(StorageError::InvalidKey(format!(
            "blob hash {blake3_hex:?} is not 64 hex characters"
        )));
    }
    let hash = hash.to_ascii_lowercase();
    Ok(format!("blobs/{}/{}/{hash}", &hash[0..2], &hash[2..4]))
}

/// A unique staging key for an in-progress put.
pub fn staging_key() -> String {
    format!("_staging/{}.part", ulid::Ulid::new())
}

/// A unique canary key for backend health probes.
pub fn canary_key() -> String {
    format!("_canary/{}", ulid::Ulid::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_traversal_and_absolute_keys() {
        for key in [
            "",
            "/etc/passwd",
            "../secret",
            "a/../../b",
            "a/./b",
            "a//b",
            "a\\b",
            "a\0b",
            "a/\u{7f}",
        ] {
            assert!(validate_key(key).is_err(), "accepted {key:?}");
        }
    }

    #[test]
    fn accepts_normal_keys() {
        for key in ["blobs/ab/cd/hash", "_staging/x.part", "a", "a/b-c_d"] {
            validate_key(key).expect("valid key");
        }
    }

    #[test]
    fn blob_keys_are_sharded() {
        let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert_eq!(blob_key(hash).expect("key"), format!("blobs/01/23/{hash}"));
    }

    #[test]
    fn blob_key_rejects_bad_hashes() {
        assert!(blob_key("abc").is_err());
        assert!(blob_key(&"z".repeat(64)).is_err());
        assert!(
            blob_key("../0123456789012345678901234567890123456789012345678901234567890123")
                .is_err()
        );
    }

    #[test]
    fn prefixes_allow_trailing_slash() {
        assert!(validate_prefix("").is_ok());
        assert!(validate_prefix("blobs/").is_ok());
        assert!(validate_prefix("../").is_err());
    }
}
