//! Identifier and time helpers.

use std::time::{SystemTime, UNIX_EPOCH};

/// Generate a new ULID string (26 chars, Crockford base32, sortable).
pub fn new_id() -> String {
    ulid::Ulid::new().to_string()
}

/// Current wall-clock time as Unix epoch milliseconds.
///
/// The schema stores every timestamp this way so SQLite and Postgres share
/// identical integer semantics and range queries stay index-friendly.
pub fn now_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_millis()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_and_ulid_shaped() {
        let ids: Vec<String> = (0..100).map(|_| new_id()).collect();
        for id in &ids {
            assert_eq!(id.len(), 26);
            assert!(id.chars().all(|c| c.is_ascii_alphanumeric()));
        }
        let unique: std::collections::BTreeSet<&String> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len());
        // Lexicographic ordering follows the embedded timestamp; ULIDs created
        // in different milliseconds therefore sort.
        assert!(ulid::Ulid::from_string(&ids[0]).is_ok());
    }

    #[test]
    fn now_ms_is_plausible() {
        assert!(now_ms() > 1_700_000_000_000);
    }
}
