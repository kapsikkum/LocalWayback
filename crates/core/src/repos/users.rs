//! Users (minimal Phase 1 support: identity rows for auth work in later phases).

use sqlx::SqlitePool;

use crate::error::{CoreError, Result};
use crate::ids::{new_id, now_ms};

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct UserRecord {
    pub id: String,
    pub username: String,
    pub password_hash: Option<String>,
    pub role: String,
    pub quota_bytes: Option<i64>,
    pub used_bytes: i64,
    pub totp_secret: Option<String>,
    pub disabled: bool,
    pub created_at: i64,
    pub last_login_at: Option<i64>,
}

pub async fn create(
    pool: &SqlitePool,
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
    let result = sqlx::query(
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

pub async fn get(pool: &SqlitePool, id: &str) -> Result<Option<UserRecord>> {
    let row = sqlx::query_as::<_, UserRecord>(
        "SELECT id, username, password_hash, role, quota_bytes, used_bytes,
                totp_secret, disabled, created_at, last_login_at
         FROM users WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_by_username(pool: &SqlitePool, username: &str) -> Result<Option<UserRecord>> {
    let row = sqlx::query_as::<_, UserRecord>(
        "SELECT id, username, password_hash, role, quota_bytes, used_bytes,
                totp_secret, disabled, created_at, last_login_at
         FROM users WHERE username = ?",
    )
    .bind(username)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn list(pool: &SqlitePool) -> Result<Vec<UserRecord>> {
    let rows = sqlx::query_as::<_, UserRecord>(
        "SELECT id, username, password_hash, role, quota_bytes, used_bytes,
                totp_secret, disabled, created_at, last_login_at
         FROM users ORDER BY username",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn count(pool: &SqlitePool) -> Result<i64> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(pool)
        .await?;
    Ok(count)
}
