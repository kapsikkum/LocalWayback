//! User, quota, token and collection-visibility administration.
//!
//! The JSON API and the server-rendered console both call these functions, so
//! the last-admin guard and the audit trail have exactly one implementation.
//! Password material is hashed here through `localwayback-auth` and is never
//! returned, logged or written to the audit log.

use localwayback_auth::{self as auth, AuthPrincipal};
use localwayback_core::CoreError;
use localwayback_core::domain::{UserRole, Visibility};
use localwayback_core::ids::now_ms;
use localwayback_core::repos::{collections, users};
use serde::{Deserialize, Serialize};
use sqlx::AnyPool;

use crate::commands::audit_change_as;
use crate::error::{AdminError, Result};
use crate::state::AdminState;
use localwayback_core::db::DbBool;

/// Audit actor when no authenticated principal is present (auth disabled).
pub const ACTOR: &str = "admin";

/// The acting name, taken from the request principal when one exists.
pub fn actor_name(principal: Option<&AuthPrincipal>) -> String {
    principal
        .map(|principal| principal.name.trim())
        .filter(|name| !name.is_empty() && *name != "anonymous")
        .map(str::to_string)
        .unwrap_or_else(|| ACTOR.to_string())
}

/// The shared request extractor (one implementation in `state`).
pub use crate::state::Actor;

/// One row in the admin users table.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct UserSummary {
    pub id: String,
    pub username: String,
    pub role: String,
    pub quota_bytes: Option<i64>,
    pub used_bytes: i64,
    pub disabled: DbBool,
    pub created_at: i64,
    pub last_login_at: Option<i64>,
    pub open_sessions: i64,
}

/// Request body for `POST /api/v1/admin/users`.
#[derive(Debug, Deserialize)]
pub struct NewUser {
    pub username: String,
    pub password: String,
    #[serde(default = "default_role")]
    pub role: String,
    #[serde(default)]
    pub quota_bytes: Option<i64>,
}

fn default_role() -> String {
    "viewer".to_string()
}

/// Request body for `PATCH /api/v1/admin/users/{id}`.
///
/// `quota_bytes` is a double option: missing leaves the quota unchanged, JSON
/// `null` clears it (unlimited), and a number sets it.
#[derive(Debug, Default, Deserialize)]
pub struct UserPatch {
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_option")]
    pub quota_bytes: Option<Option<i64>>,
    #[serde(default)]
    pub disabled: Option<bool>,
    #[serde(default)]
    pub force_logout: bool,
}

fn deserialize_optional_option<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Option<i64>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<i64>::deserialize(deserializer).map(Some)
}

/// Request body for `POST /api/v1/admin/users/{id}/tokens`.
#[derive(Debug, Default, Deserialize)]
pub struct NewToken {
    pub name: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Absolute epoch milliseconds. Takes precedence over `expires_in_days`.
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub expires_in_days: Option<i64>,
}

/// A stored API token. The raw secret is never part of this type.
#[derive(Debug, Clone, Serialize)]
pub struct TokenSummary {
    pub id: String,
    pub name: String,
    pub scopes: Vec<String>,
    pub expires_at: Option<i64>,
    pub last_used_at: Option<i64>,
    pub created_at: i64,
}

/// A newly minted token. `token` is returned exactly once.
#[derive(Debug, Clone, Serialize)]
pub struct CreatedUserToken {
    pub id: String,
    pub name: String,
    pub scopes: Vec<String>,
    pub token: String,
    pub expires_at: Option<i64>,
}

/// Request body for `PATCH /api/v1/admin/collections/{slug}/visibility`.
#[derive(Debug, Deserialize)]
pub struct VisibilityPatch {
    pub visibility: String,
}

/// A collection and its current visibility.
#[derive(Debug, Clone, Serialize)]
pub struct CollectionVisibility {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub visibility: String,
}

/// Format a quota for the console. `None` means unlimited.
pub fn format_quota(quota_bytes: Option<i64>) -> String {
    match quota_bytes {
        None => "unlimited".to_string(),
        Some(bytes) => format_bytes(bytes),
    }
}

fn format_bytes(bytes: i64) -> String {
    if bytes < 0 {
        return "0 B".to_string();
    }
    let bytes = bytes as u64;
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    const TIB: u64 = GIB * 1024;
    if bytes >= TIB {
        format!("{:.2} TiB", bytes as f64 / TIB as f64)
    } else if bytes >= GIB {
        format!("{:.2} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

fn role_of(value: &str) -> Result<UserRole> {
    value
        .parse::<UserRole>()
        .map_err(|err: CoreError| AdminError::Invalid(err.to_string()))
}

fn visibility_of(value: &str) -> Result<Visibility> {
    value
        .parse::<Visibility>()
        .map_err(|err: CoreError| AdminError::Invalid(err.to_string()))
}

fn normalize_username(value: &str) -> Result<String> {
    let name = value.trim();
    if name.is_empty() {
        return Err(AdminError::Invalid(
            "username must not be empty".to_string(),
        ));
    }
    if name.chars().count() > 64 {
        return Err(AdminError::Invalid(
            "username must be at most 64 characters".to_string(),
        ));
    }
    if name.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return Err(AdminError::Invalid(
            "username must not contain whitespace or control characters".to_string(),
        ));
    }
    Ok(name.to_string())
}

fn validate_quota(quota: Option<i64>) -> Result<Option<i64>> {
    if let Some(bytes) = quota
        && bytes < 0
    {
        return Err(AdminError::Invalid(
            "quota_bytes must not be negative".to_string(),
        ));
    }
    Ok(quota)
}

fn auth_error(err: auth::AuthError) -> AdminError {
    match err {
        auth::AuthError::Database(err) => AdminError::Database(err),
        auth::AuthError::Core(err) => AdminError::Core(err),
        other => AdminError::Invalid(other.to_string()),
    }
}

fn core_error(err: CoreError) -> AdminError {
    match err {
        CoreError::NotFound(message) => AdminError::NotFound(message),
        CoreError::InvalidInput(message) => AdminError::Invalid(message),
        CoreError::Conflict(message) => AdminError::Conflict(message),
        other => AdminError::Core(other),
    }
}

fn now_seconds() -> i64 {
    now_ms()
}

/// List every account, newest additions included, with live session counts.
pub async fn list_users(pool: &AnyPool) -> Result<Vec<UserSummary>> {
    let rows = localwayback_core::db::query_as::<UserSummary>(
        "SELECT u.id, u.username, u.role, u.quota_bytes, u.used_bytes, u.disabled,
                u.created_at, u.last_login_at,
                (SELECT COUNT(*) FROM sessions s
                 WHERE s.user_id = u.id AND s.expires_at > ?) AS open_sessions
         FROM users u
         ORDER BY LOWER(u.username), u.id",
    )
    .bind(now_seconds())
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Fetch one account.
pub async fn get_user(pool: &AnyPool, id: &str) -> Result<UserSummary> {
    let row = localwayback_core::db::query_as::<UserSummary>(
        "SELECT u.id, u.username, u.role, u.quota_bytes, u.used_bytes, u.disabled,
                u.created_at, u.last_login_at,
                (SELECT COUNT(*) FROM sessions s
                 WHERE s.user_id = u.id AND s.expires_at > ?) AS open_sessions
         FROM users u WHERE u.id = ?",
    )
    .bind(now_seconds())
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| AdminError::NotFound(format!("user {id}")))?;
    Ok(row)
}

/// Create an account with an Argon2id password.
pub async fn create_user(state: &AdminState, actor: &str, request: NewUser) -> Result<UserSummary> {
    state.ensure_enabled()?;
    let username = normalize_username(&request.username)?;
    let role = role_of(request.role.trim())?;
    let quota = validate_quota(request.quota_bytes)?;
    let hash = auth::hash_password(&request.password).map_err(auth_error)?;
    let id = users::create(&state.pool, &username, Some(hash.as_str()), role.as_str())
        .await
        .map_err(core_error)?;

    if quota.is_some() {
        localwayback_core::db::query("UPDATE users SET quota_bytes = ? WHERE id = ?")
            .bind(quota)
            .bind(&id)
            .execute(&state.pool)
            .await?;
    }

    let summary = get_user(&state.pool, &id).await?;
    audit_change_as(
        state,
        actor,
        "user.create",
        "user",
        &id,
        serde_json::json!({
            "username": username,
            "role": role.as_str(),
            "quota_bytes": quota,
        }),
    )
    .await?;
    Ok(summary)
}

/// Update role, quota and disabled state. Refuses to remove the final enabled
/// administrator and revokes sessions when an account is disabled or the
/// caller explicitly asks for a force logout.
pub async fn update_user(
    state: &AdminState,
    actor: &str,
    id: &str,
    patch: UserPatch,
) -> Result<UserSummary> {
    state.ensure_enabled()?;
    let current = get_user(&state.pool, id).await?;
    let current_role = current.role.parse::<UserRole>().unwrap_or(UserRole::Viewer);
    let role = match patch.role.as_deref() {
        Some(value) => role_of(value.trim())?,
        None => current_role,
    };
    let disabled = patch.disabled.unwrap_or(*current.disabled);
    let quota = match patch.quota_bytes {
        Some(value) => validate_quota(value)?,
        None => current.quota_bytes,
    };

    let loses_admin = current_role == UserRole::Admin
        && !*current.disabled
        && (role != UserRole::Admin || disabled);
    if loses_admin {
        ensure_other_admin(&state.pool, id).await?;
    }

    localwayback_core::db::query(
        "UPDATE users SET role = ?, quota_bytes = ?, disabled = ? WHERE id = ?",
    )
    .bind(role.as_str())
    .bind(quota)
    .bind(localwayback_core::db::DbBool(disabled))
    .bind(id)
    .execute(&state.pool)
    .await?;

    let revoked = patch.force_logout || (disabled && !*current.disabled);
    if revoked {
        auth::session::delete_sessions_for_user(&state.pool, id)
            .await
            .map_err(auth_error)?;
    }

    let only_logout =
        patch.role.is_none() && patch.quota_bytes.is_none() && patch.disabled.is_none();
    let action = if only_logout && revoked {
        "user.force_logout"
    } else {
        "user.update"
    };
    audit_change_as(
        state,
        actor,
        action,
        "user",
        id,
        serde_json::json!({
            "username": current.username,
            "from": {
                "role": current.role,
                "quota_bytes": current.quota_bytes,
                "disabled": *current.disabled,
            },
            "to": {
                "role": role.as_str(),
                "quota_bytes": quota,
                "disabled": disabled,
            },
            "sessions_revoked": revoked,
        }),
    )
    .await?;

    get_user(&state.pool, id).await
}

/// Revoke every session for one account without changing its role.
pub async fn force_logout(state: &AdminState, actor: &str, id: &str) -> Result<()> {
    state.ensure_enabled()?;
    let user = get_user(&state.pool, id).await?;
    auth::session::delete_sessions_for_user(&state.pool, id)
        .await
        .map_err(auth_error)?;
    audit_change_as(
        state,
        actor,
        "user.force_logout",
        "user",
        id,
        serde_json::json!({"username": user.username, "sessions_before": user.open_sessions}),
    )
    .await?;
    Ok(())
}

/// Soft-delete: disable the account and keep the row so audit history and
/// ownership references stay valid.
pub async fn delete_user(state: &AdminState, actor: &str, id: &str) -> Result<UserSummary> {
    state.ensure_enabled()?;
    let current = get_user(&state.pool, id).await?;
    if *current.disabled {
        return Ok(current);
    }
    if current.role == UserRole::Admin.as_str() {
        ensure_other_admin(&state.pool, id).await?;
    }
    localwayback_core::db::query("UPDATE users SET disabled = 1 WHERE id = ?")
        .bind(id)
        .execute(&state.pool)
        .await?;
    auth::session::delete_sessions_for_user(&state.pool, id)
        .await
        .map_err(auth_error)?;
    audit_change_as(
        state,
        actor,
        "user.delete",
        "user",
        id,
        serde_json::json!({
            "username": current.username,
            "soft_delete": true,
        }),
    )
    .await?;
    get_user(&state.pool, id).await
}

async fn ensure_other_admin(pool: &AnyPool, id: &str) -> Result<()> {
    let others: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM users
         WHERE role = 'admin' AND disabled = 0 AND id <> ?",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    if others == 0 {
        return Err(AdminError::Conflict(
            "cannot disable or demote the last enabled admin".to_string(),
        ));
    }
    Ok(())
}

/// List stored tokens for one user without secrets.
pub async fn list_tokens(pool: &AnyPool, user_id: &str) -> Result<Vec<TokenSummary>> {
    ensure_user(pool, user_id).await?;
    let rows = localwayback_core::db::query_as::<TokenRow>(
        "SELECT id, name, scopes, expires_at, last_used_at, created_at
         FROM api_tokens WHERE user_id = ?
         ORDER BY created_at DESC, id DESC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(TokenRow::summary).collect())
}

/// Mint a token. The raw value is only in the returned struct.
pub async fn create_user_token(
    state: &AdminState,
    actor: &str,
    user_id: &str,
    request: NewToken,
) -> Result<CreatedUserToken> {
    state.ensure_enabled()?;
    let user = ensure_user(&state.pool, user_id).await?;
    if let Some(days) = request.expires_in_days
        && !(1..=36_500).contains(&days)
    {
        return Err(AdminError::Invalid(
            "expires_in_days must be between 1 and 36500".to_string(),
        ));
    }
    let expires_at = request.expires_at.or_else(|| {
        request
            .expires_in_days
            .map(|days| now_ms().saturating_add(days.saturating_mul(86_400_000)))
    });
    let created = auth::token::create_token(
        &state.pool,
        user_id,
        &request.name,
        &request.scopes,
        expires_at,
    )
    .await
    .map_err(auth_error)?;

    audit_change_as(
        state,
        actor,
        "user.token.create",
        "user",
        user_id,
        serde_json::json!({
            "username": user.username,
            "token_id": &created.id,
            "name": &request.name,
            "scopes": &created.scopes,
            "expires_at": expires_at,
        }),
    )
    .await?;

    Ok(CreatedUserToken {
        id: created.id,
        name: request.name.trim().to_string(),
        scopes: created.scopes,
        token: created.token,
        expires_at,
    })
}

/// Revoke one token, checking that it belongs to the named user.
pub async fn revoke_user_token(
    state: &AdminState,
    actor: &str,
    user_id: &str,
    token_id: &str,
) -> Result<bool> {
    state.ensure_enabled()?;
    let user = ensure_user(&state.pool, user_id).await?;
    let owned: Option<String> = localwayback_core::db::query_scalar(
        "SELECT id FROM api_tokens WHERE id = ? AND user_id = ?",
    )
    .bind(token_id)
    .bind(user_id)
    .fetch_optional(&state.pool)
    .await?;
    if owned.is_none() {
        return Err(AdminError::NotFound(format!(
            "token {token_id} for user {user_id}"
        )));
    }
    let changed = auth::token::revoke_token(&state.pool, token_id)
        .await
        .map_err(auth_error)?;
    if changed {
        audit_change_as(
            state,
            actor,
            "user.token.revoke",
            "user",
            user_id,
            serde_json::json!({"username": user.username, "token_id": token_id}),
        )
        .await?;
    }
    Ok(changed)
}

/// Collections and their visibility.
pub async fn list_collection_visibility(pool: &AnyPool) -> Result<Vec<CollectionVisibility>> {
    let rows = collections::list(pool).await.map_err(core_error)?;
    Ok(rows
        .into_iter()
        .map(|collection| CollectionVisibility {
            id: collection.id,
            slug: collection.slug,
            name: collection.name,
            visibility: collection.visibility,
        })
        .collect())
}

/// Change one collection's visibility and audit the before/after values.
pub async fn set_collection_visibility(
    state: &AdminState,
    actor: &str,
    slug: &str,
    visibility: &str,
) -> Result<CollectionVisibility> {
    state.ensure_enabled()?;
    let visibility = visibility_of(visibility.trim())?;
    let collection = collections::get_by_slug(&state.pool, slug)
        .await
        .map_err(core_error)?
        .ok_or_else(|| AdminError::NotFound(format!("collection {slug}")))?;
    if collection.visibility != visibility.as_str() {
        localwayback_core::db::query(
            "UPDATE collections SET visibility = ?, updated_at = ? WHERE slug = ?",
        )
        .bind(visibility.as_str())
        .bind(now_ms())
        .bind(slug)
        .execute(&state.pool)
        .await?;
        audit_change_as(
            state,
            actor,
            "collection.visibility",
            "collection",
            &collection.id,
            serde_json::json!({
                "slug": &collection.slug,
                "from": &collection.visibility,
                "to": visibility.as_str(),
            }),
        )
        .await?;
    }
    Ok(CollectionVisibility {
        id: collection.id,
        slug: collection.slug,
        name: collection.name,
        visibility: visibility.as_str().to_string(),
    })
}

async fn ensure_user(pool: &AnyPool, user_id: &str) -> Result<users::UserRecord> {
    users::get(pool, user_id)
        .await
        .map_err(core_error)?
        .ok_or_else(|| AdminError::NotFound(format!("user {user_id}")))
}

#[derive(sqlx::FromRow)]
struct TokenRow {
    id: String,
    name: String,
    scopes: Option<String>,
    expires_at: Option<i64>,
    last_used_at: Option<i64>,
    created_at: i64,
}

impl TokenRow {
    fn summary(self) -> TokenSummary {
        let scopes = self
            .scopes
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|scope| !scope.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>();
        TokenSummary {
            id: self.id,
            name: self.name,
            scopes: if scopes.is_empty() {
                vec!["read".to_string()]
            } else {
                scopes
            },
            expires_at: self.expires_at,
            last_used_at: self.last_used_at,
            created_at: self.created_at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_labels_are_human_readable() {
        assert_eq!(format_quota(None), "unlimited");
        assert_eq!(format_quota(Some(0)), "0 B");
        assert_eq!(format_quota(Some(1024)), "1.0 KiB");
        assert_eq!(format_quota(Some(100 * 1024 * 1024 * 1024)), "100.00 GiB");
    }

    #[test]
    fn unknown_roles_are_rejected_with_the_expected_list() {
        let error = role_of("owner").expect_err("unknown role");
        assert!(error.to_string().contains("unknown UserRole"));
        assert!(error.to_string().contains("admin"));
    }

    #[test]
    fn usernames_are_trimmed_and_guarded() {
        assert_eq!(
            normalize_username("  archivist ").expect("trim"),
            "archivist"
        );
        assert!(normalize_username("   ").is_err());
        assert!(normalize_username("two words").is_err());
    }
}
