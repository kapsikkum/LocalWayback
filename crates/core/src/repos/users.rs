//! Users (minimal Phase 1 support: identity rows for auth work in later phases).

use sqlx::AnyPool;

use crate::db::DbBool;
use crate::error::{CoreError, Result};
use crate::ids::{new_id, now_ms};

#[derive(Clone, sqlx::FromRow)]
pub struct UserRecord {
    pub id: String,
    pub username: String,
    pub password_hash: Option<String>,
    pub role: String,
    pub quota_bytes: Option<i64>,
    pub used_bytes: i64,
    pub totp_secret: Option<String>,
    pub disabled: DbBool,
    pub created_at: i64,
    pub last_login_at: Option<i64>,
}

impl std::fmt::Debug for UserRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UserRecord")
            .field("id", &self.id)
            .field("username", &self.username)
            .field(
                "password_hash",
                &self.password_hash.as_ref().map(|_| "<redacted>"),
            )
            .field("role", &self.role)
            .field("quota_bytes", &self.quota_bytes)
            .field("used_bytes", &self.used_bytes)
            .field(
                "totp_secret",
                &self.totp_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("disabled", &self.disabled)
            .field("created_at", &self.created_at)
            .field("last_login_at", &self.last_login_at)
            .finish()
    }
}

pub async fn create(
    pool: &AnyPool,
    username: &str,
    password_hash: Option<&str>,
    role: &str,
) -> Result<String> {
    if username.trim().is_empty() {
        return Err(CoreError::InvalidInput(
            "username must not be empty".to_string(),
        ));
    }
    let id = new_id();
    let result = crate::db::query(
        "INSERT INTO users (id, username, password_hash, role, created_at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(username)
    .bind(password_hash)
    .bind(role)
    .bind(now_ms())
    .execute(pool)
    .await;

    match result {
        Ok(_) => Ok(id),
        Err(sqlx::Error::Database(err)) if err.is_unique_violation() => Err(CoreError::Conflict(
            format!("username {username:?} already exists"),
        )),
        Err(err) => Err(CoreError::Database(err)),
    }
}

pub async fn get(pool: &AnyPool, id: &str) -> Result<Option<UserRecord>> {
    let row = crate::db::query_as::<UserRecord>(
        "SELECT id, username, password_hash, role, quota_bytes, used_bytes,
                totp_secret, disabled, created_at, last_login_at
         FROM users WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_by_username(pool: &AnyPool, username: &str) -> Result<Option<UserRecord>> {
    let row = crate::db::query_as::<UserRecord>(
        "SELECT id, username, password_hash, role, quota_bytes, used_bytes,
                totp_secret, disabled, created_at, last_login_at
         FROM users WHERE username = ?",
    )
    .bind(username)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn list(pool: &AnyPool) -> Result<Vec<UserRecord>> {
    let rows = crate::db::query_as::<UserRecord>(
        "SELECT id, username, password_hash, role, quota_bytes, used_bytes,
                totp_secret, disabled, created_at, last_login_at
         FROM users ORDER BY username",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn count(pool: &AnyPool) -> Result<i64> {
    let count: i64 = crate::db::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(pool)
        .await?;
    Ok(count)
}

/// Replace a user's Argon2id PHC string.
pub async fn set_password(pool: &AnyPool, username: &str, password_hash: &str) -> Result<()> {
    let result = crate::db::query("UPDATE users SET password_hash = ? WHERE username = ?")
        .bind(password_hash)
        .bind(username)
        .execute(pool)
        .await?;
    if result.rows_affected() == 0 {
        return Err(CoreError::NotFound(format!("user {username:?}")));
    }
    Ok(())
}

/// Enable or disable an account.
pub async fn set_disabled(pool: &AnyPool, username: &str, disabled: bool) -> Result<()> {
    let result = crate::db::query("UPDATE users SET disabled = ? WHERE username = ?")
        .bind(DbBool(disabled))
        .bind(username)
        .execute(pool)
        .await?;
    if result.rows_affected() == 0 {
        return Err(CoreError::NotFound(format!("user {username:?}")));
    }
    Ok(())
}

/// Record a successful login.
pub async fn mark_login(pool: &AnyPool, user_id: &str) -> Result<()> {
    crate::db::query("UPDATE users SET last_login_at = ? WHERE id = ?")
        .bind(now_ms())
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Add completed uploaded bytes to a user's quota usage.
pub async fn add_used_bytes(pool: &AnyPool, user_id: &str, bytes: i64) -> Result<()> {
    crate::db::query("UPDATE users SET used_bytes = used_bytes + ? WHERE id = ?")
        .bind(bytes.max(0))
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(())
}
