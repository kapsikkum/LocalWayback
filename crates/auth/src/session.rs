//! Cookie session storage.
//!
//! Raw session identifiers never reach the database: only their SHA-256
//! digest is stored. A session has both an absolute expiry (`expires_at`) and
//! an idle expiry derived from `last_seen_at`.

use std::time::Duration;

use localwayback_core::domain::UserRole;
use localwayback_core::ids::{new_id, now_ms};
use sha2::{Digest, Sha256};
use sqlx::AnyPool;

use crate::AuthError;
use localwayback_core::db::DbBool;

/// Cookie carrying the session secret.
pub const SESSION_COOKIE: &str = "lw_session";
/// Cookie carrying the double-submit CSRF token.
pub const CSRF_COOKIE: &str = "lw_csrf";

#[derive(Debug, Clone, sqlx::FromRow)]
struct SessionRow {
    id: String,
    user_id: String,
    csrf: Option<String>,
    expires_at: i64,
    last_seen_at: i64,
    username: String,
    role: String,
    disabled: DbBool,
}

/// A freshly created session. The raw token and CSRF value are only available
/// here, once, so they can be set as cookies.
#[derive(Clone)]
pub struct CreatedSession {
    pub session_id: String,
    pub token: String,
    pub csrf: String,
    pub expires_at: i64,
    pub idle_expires_at: i64,
}

impl std::fmt::Debug for CreatedSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreatedSession")
            .field("session_id", &self.session_id)
            .field("expires_at", &self.expires_at)
            .field("idle_expires_at", &self.idle_expires_at)
            .finish_non_exhaustive()
    }
}

/// A stored session for an account's session list. Never includes the token
/// hash or CSRF secret.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SessionSummary {
    pub id: String,
    pub user_agent: Option<String>,
    pub ip: Option<String>,
    pub created_at: i64,
    pub last_seen_at: i64,
    pub expires_at: i64,
}

/// A session resolved to its user.
#[derive(Debug, Clone)]
pub struct SessionUser {
    pub session_id: String,
    pub user_id: String,
    pub username: String,
    pub role: UserRole,
    pub csrf: String,
    pub expires_at: i64,
    pub last_seen_at: i64,
}

/// Hash a session token for storage.
pub fn token_hash(raw: &str) -> String {
    hex::encode(Sha256::digest(raw.as_bytes()))
}

/// Generate a new 128-bit session id as lowercase hex.
pub fn new_session_token() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

/// Generate a CSRF token (128-bit, lowercase hex).
pub fn new_csrf_token() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

/// Persist a new session. `absolute` is the hard lifetime; `idle` is the
/// inactivity window refreshed on every authenticated request.
pub async fn create_session(
    pool: &AnyPool,
    user_id: &str,
    idle: Duration,
    absolute: Duration,
    user_agent: Option<&str>,
    ip: Option<&str>,
) -> Result<CreatedSession, AuthError> {
    let now = now_ms();
    let idle_ms = i64::try_from(idle.as_millis()).unwrap_or(i64::MAX);
    let absolute_ms = i64::try_from(absolute.as_millis()).unwrap_or(i64::MAX);
    let token = new_session_token();
    let csrf = new_csrf_token();
    let session_id = new_id();
    let expires_at = now.saturating_add(absolute_ms);
    let idle_expires_at = now.saturating_add(idle_ms);

    localwayback_core::db::query(
        "INSERT INTO sessions
            (id, user_id, token_hash, csrf, user_agent, ip, expires_at, created_at, last_seen_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&session_id)
    .bind(user_id)
    .bind(token_hash(&token))
    .bind(&csrf)
    .bind(user_agent)
    .bind(ip)
    .bind(expires_at)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;

    Ok(CreatedSession {
        session_id,
        token,
        csrf,
        expires_at,
        idle_expires_at,
    })
}

/// Resolve a raw session token. Expired sessions are deleted. `last_seen_at`
/// is refreshed on success.
pub async fn authenticate_session(
    pool: &AnyPool,
    raw: &str,
    idle: Duration,
    now: i64,
) -> Result<Option<SessionUser>, AuthError> {
    let row = localwayback_core::db::query_as::<SessionRow>(
        "SELECT s.id, s.user_id, s.csrf, s.expires_at, s.last_seen_at,
                u.username, u.role, u.disabled
         FROM sessions s
         JOIN users u ON u.id = s.user_id
         WHERE s.token_hash = ?",
    )
    .bind(token_hash(raw))
    .fetch_optional(pool)
    .await?;

    let Some(row) = row else {
        return Ok(None);
    };

    let idle_ms = i64::try_from(idle.as_millis()).unwrap_or(i64::MAX);
    let expired = row.expires_at <= now || row.last_seen_at.saturating_add(idle_ms) <= now;
    if expired || *row.disabled {
        let _ = localwayback_core::db::query("DELETE FROM sessions WHERE id = ?")
            .bind(&row.id)
            .execute(pool)
            .await;
        return Ok(None);
    }

    localwayback_core::db::query("UPDATE sessions SET last_seen_at = ? WHERE id = ?")
        .bind(now)
        .bind(&row.id)
        .execute(pool)
        .await?;

    Ok(Some(SessionUser {
        session_id: row.id,
        user_id: row.user_id,
        username: row.username,
        role: row.role.parse::<UserRole>().unwrap_or(UserRole::Viewer),
        csrf: row.csrf.unwrap_or_default(),
        expires_at: row.expires_at,
        last_seen_at: now,
    }))
}

/// Delete a session by raw token. Used by logout.
pub async fn delete_session(pool: &AnyPool, raw: &str) -> Result<(), AuthError> {
    localwayback_core::db::query("DELETE FROM sessions WHERE token_hash = ?")
        .bind(token_hash(raw))
        .execute(pool)
        .await?;
    Ok(())
}

/// Delete one session row by id (force logout from the admin console).
pub async fn delete_session_by_id(pool: &AnyPool, id: &str) -> Result<(), AuthError> {
    localwayback_core::db::query("DELETE FROM sessions WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Force logout everywhere for one user.
pub async fn delete_sessions_for_user(pool: &AnyPool, user_id: &str) -> Result<(), AuthError> {
    localwayback_core::db::query("DELETE FROM sessions WHERE user_id = ?")
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// List live sessions for one account, newest activity first.
pub async fn list_sessions(
    pool: &AnyPool,
    user_id: &str,
    now: i64,
    idle: Duration,
) -> Result<Vec<SessionSummary>, AuthError> {
    let idle_ms = i64::try_from(idle.as_millis()).unwrap_or(i64::MAX);
    let rows = localwayback_core::db::query_as::<SessionSummary>(
        "SELECT id, user_agent, ip, created_at, last_seen_at, expires_at
         FROM sessions
         WHERE user_id = ? AND expires_at > ? AND last_seen_at + ? > ?
         ORDER BY last_seen_at DESC, created_at DESC",
    )
    .bind(user_id)
    .bind(now)
    .bind(idle_ms)
    .bind(now)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Delete every session for one account except the current one.
pub async fn delete_other_sessions(
    pool: &AnyPool,
    user_id: &str,
    keep_session_id: &str,
) -> Result<u64, AuthError> {
    let result = localwayback_core::db::query("DELETE FROM sessions WHERE user_id = ? AND id <> ?")
        .bind(user_id)
        .bind(keep_session_id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_tokens_are_128_bits_of_hex() {
        let token = new_session_token();
        assert_eq!(token.len(), 32);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(token, new_session_token());
    }

    #[test]
    fn hashes_are_stable_and_do_not_contain_the_token() {
        let token = new_session_token();
        let hash = token_hash(&token);
        assert_eq!(hash, token_hash(&token));
        assert_eq!(hash.len(), 64);
        assert!(!hash.contains(&token));
    }
}
