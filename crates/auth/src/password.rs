//! Argon2id password hashing.
//!
//! Hashes are unwrapped from the database only inside this module. The wrapper
//! type redacts itself from `Debug` output so a stray `tracing::debug!` call
//! cannot write a password hash to the log.

use std::fmt;
use std::sync::OnceLock;

use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};

use crate::AuthError;

/// Minimum accepted password length, in Unicode scalar values.
pub const MIN_PASSWORD_LENGTH: usize = 12;

/// An Argon2id PHC string. `Debug` and `Display` never reveal the hash.
#[derive(Clone, PartialEq, Eq)]
pub struct HashedPassword(String);

impl HashedPassword {
    /// Database representation. Callers must not log the result.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consume the wrapper, yielding the PHC string for storage.
    pub fn into_string(self) -> String {
        self.0
    }

    /// Wrap a hash read from the database. Verification validates the PHC
    /// structure; this constructor only marks intent.
    pub fn from_stored(value: impl Into<String>) -> Self {
        Self(value.into())
    }
}

impl fmt::Debug for HashedPassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<argon2id hash>")
    }
}

impl fmt::Display for HashedPassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<argon2id hash>")
    }
}

/// Hash a password with Argon2id and a fresh random salt.
pub fn hash_password(password: &str) -> Result<HashedPassword, AuthError> {
    if password.chars().count() < MIN_PASSWORD_LENGTH {
        return Err(AuthError::PasswordTooShort);
    }
    let hash = Argon2::default()
        .hash_password(password.as_bytes())
        .map_err(|_| AuthError::Hash)?;
    Ok(HashedPassword(hash.to_string()))
}

/// Verify a password against a stored PHC string in constant time relative to
/// the hash contents. Malformed hashes simply fail.
pub fn verify_password(password: &str, stored: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(stored) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

/// Burn the same work as a real verification when the account does not exist,
/// so response time does not reveal whether a username is registered.
pub fn verify_dummy(password: &str) {
    static DUMMY: OnceLock<String> = OnceLock::new();
    let hash = DUMMY.get_or_init(|| {
        Argon2::default()
            .hash_password(b"localwayback-dummy-password")
            .map(|hash| hash.to_string())
            .unwrap_or_default()
    });
    if !hash.is_empty() {
        let _ = verify_password(password, hash);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_and_verifies() {
        let hash = hash_password("correct horse battery").expect("hash");
        assert!(hash.as_str().starts_with("$argon2id$"));
        assert!(verify_password("correct horse battery", hash.as_str()));
        assert!(!verify_password("wrong horse battery", hash.as_str()));
    }

    #[test]
    fn rejects_short_passwords() {
        let err = hash_password("too short").err().expect("error");
        assert!(matches!(err, AuthError::PasswordTooShort));
    }

    #[test]
    fn debug_and_display_never_leak_the_hash() {
        let hash = hash_password("correct horse battery").expect("hash");
        let stored = hash.as_str().to_string();
        assert_eq!(format!("{hash:?}"), "<argon2id hash>");
        assert_eq!(format!("{hash}"), "<argon2id hash>");
        assert!(!format!("{hash:?}").contains("$argon2"));
        assert!(hash.into_string().contains("$argon2"));
        // The original value stayed usable before being consumed.
        assert!(stored.starts_with("$argon2id$"));
    }
}
