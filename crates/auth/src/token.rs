//! API bearer tokens.
//!
//! Tokens are 256-bit secrets shown to the operator exactly once. Only a
//! SHA-256 digest is stored; the secret has enough entropy that a slow KDF is
//! unnecessary for a lookup key.

use localwayback_core::domain::UserRole;
use localwayback_core::ids::{new_id, now_ms};
use sha2::{Digest, Sha256};
use sqlx::AnyPool;

use crate::AuthError;
use localwayback_core::db::DbBool;

const TOKEN_PREFIX: &str = "lwb_";
const VALID_SCOPES: &[&str] = &["read", "write", "admin"];

#[derive(Debug, Clone, sqlx::FromRow)]
struct TokenRow {
    user_id: String,
    scopes: Option<String>,
    expires_at: Option<i64>,
    username: String,
    role: String,
    disabled: DbBool,
}

/// A newly minted token. The value is returned once and never persisted.
#[derive(Clone)]
pub struct CreatedToken {
    pub id: String,
    pub token: String,
    pub scopes: Vec<String>,
}

impl std::fmt::Debug for CreatedToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreatedToken")
            .field("id", &self.id)
            .field("scopes", &self.scopes)
            .finish_non_exhaustive()
    }
}

/// A bearer token resolved to its user and scopes.
#[derive(Debug, Clone)]
pub struct TokenUser {
    pub user_id: String,
    pub username: String,
    pub role: UserRole,
    pub scopes: Vec<String>,
}

/// Hash a raw bearer token for storage.
pub fn token_hash(raw: &str) -> String {
    hex::encode(Sha256::digest(raw.as_bytes()))
}

/// Normalise and validate caller-supplied scopes.
pub fn normalize_scopes(scopes: &[String]) -> Result<Vec<String>, AuthError> {
    let mut out = Vec::new();
    for scope in scopes {
        for piece in scope.split(',') {
            let piece = piece.trim().to_ascii_lowercase();
            if piece.is_empty() {
                continue;
            }
            if !VALID_SCOPES.contains(&piece.as_str()) {
                return Err(AuthError::InvalidInput(format!(
                    "unknown token scope {piece:?}; expected read, write or admin"
                )));
            }
            if !out.contains(&piece) {
                out.push(piece);
            }
        }
    }
    if out.is_empty() {
        out.push("read".to_string());
    }
    Ok(out)
}

/// Mint a token for a user. Returns the raw secret exactly once.
pub async fn create_token(
    pool: &AnyPool,
    user_id: &str,
    name: &str,
    scopes: &[String],
    expires_at: Option<i64>,
) -> Result<CreatedToken, AuthError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(AuthError::InvalidInput(
            "token name must not be empty".to_string(),
        ));
    }
    let scopes = normalize_scopes(scopes)?;
    let raw = format!("{TOKEN_PREFIX}{}", hex::encode(rand::random::<[u8; 32]>()));
    let id = new_id();
    let now = now_ms();

    localwayback_core::db::query(
        "INSERT INTO api_tokens
            (id, user_id, name, token_hash, scopes, expires_at, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(user_id)
    .bind(name)
    .bind(token_hash(&raw))
    .bind(scopes.join(","))
    .bind(expires_at)
    .bind(now)
    .execute(pool)
    .await?;

    Ok(CreatedToken {
        id,
        token: raw,
        scopes,
    })
}

/// Resolve a raw bearer token.
pub async fn authenticate_token(
    pool: &AnyPool,
    raw: &str,
    now: i64,
) -> Result<Option<TokenUser>, AuthError> {
    let row = localwayback_core::db::query_as::<TokenRow>(
        "SELECT t.user_id, t.scopes, t.expires_at, u.username, u.role, u.disabled
         FROM api_tokens t
         JOIN users u ON u.id = t.user_id
         WHERE t.token_hash = ?",
    )
    .bind(token_hash(raw))
    .fetch_optional(pool)
    .await?;

    let Some(row) = row else {
        return Ok(None);
    };
    if *row.disabled || row.expires_at.is_some_and(|expires| expires <= now) {
        return Ok(None);
    }

    let scopes = normalize_scopes(&[row.scopes.unwrap_or_default()])?;
    let _ =
        localwayback_core::db::query("UPDATE api_tokens SET last_used_at = ? WHERE token_hash = ?")
            .bind(now)
            .bind(token_hash(raw))
            .execute(pool)
            .await;

    Ok(Some(TokenUser {
        user_id: row.user_id,
        username: row.username,
        role: row.role.parse::<UserRole>().unwrap_or(UserRole::Viewer),
        scopes,
    }))
}

/// Revoke a token by row id. Returns false when no row matched.
pub async fn revoke_token(pool: &AnyPool, id: &str) -> Result<bool, AuthError> {
    let result = localwayback_core::db::query("DELETE FROM api_tokens WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Revoke a token only when it belongs to `user_id`.
pub async fn revoke_owned_token(
    pool: &AnyPool,
    user_id: &str,
    id: &str,
) -> Result<bool, AuthError> {
    let result =
        localwayback_core::db::query("DELETE FROM api_tokens WHERE id = ? AND user_id = ?")
            .bind(id)
            .bind(user_id)
            .execute(pool)
            .await?;
    Ok(result.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_256_bits_and_prefixed() {
        let token = format!("{TOKEN_PREFIX}{}", hex::encode(rand::random::<[u8; 32]>()));
        assert!(token.starts_with("lwb_"));
        assert_eq!(token.len(), 68);
        assert_ne!(token_hash(&token), token);
    }

    #[test]
    fn scopes_are_normalised() {
        let scopes = normalize_scopes(&["read,write".to_string()]).expect("valid");
        assert_eq!(scopes, vec!["read", "write"]);
        assert!(normalize_scopes(&["root".to_string()]).is_err());
        assert_eq!(normalize_scopes(&[]).expect("default"), vec!["read"]);
    }
}
