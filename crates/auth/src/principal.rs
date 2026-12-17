//! The resolved caller attached to every request.

use std::fmt;

use localwayback_core::Access;
use localwayback_core::domain::UserRole;
use localwayback_core::repos::items;
use serde::Serialize;
use sqlx::AnyPool;

/// Audit actor for the single-operator mode (`auth.enabled = false`).
pub const SINGLE_OPERATOR: &str = "admin";

/// How the caller proved identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthVia {
    Anonymous,
    Session,
    Bearer,
}

/// The access level a route requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RequiredAccess {
    Read,
    Write,
    /// Edit or delete existing items and collections: `curator` or better,
    /// with a `write` scope for tokens.
    Curate,
    Admin,
}

impl RequiredAccess {
    fn scope(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write | Self::Curate => "write",
            Self::Admin => "admin",
        }
    }

    fn role(self) -> UserRole {
        match self {
            Self::Read => UserRole::Viewer,
            Self::Write => UserRole::Uploader,
            Self::Curate => UserRole::Curator,
            Self::Admin => UserRole::Admin,
        }
    }
}

/// A caller resolved from a cookie session, a bearer token, or anonymous.
#[derive(Clone, Serialize)]
pub struct AuthPrincipal {
    pub authenticated: bool,
    pub user_id: Option<String>,
    pub name: String,
    pub role: UserRole,
    pub scopes: Option<Vec<String>>,
    pub via: AuthVia,
    #[serde(skip_serializing)]
    pub csrf: Option<String>,
    /// The cookie session row this principal came from, if any.
    #[serde(skip_serializing)]
    pub session_id: Option<String>,
}

impl fmt::Debug for AuthPrincipal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthPrincipal")
            .field("authenticated", &self.authenticated)
            .field("user_id", &self.user_id)
            .field("name", &self.name)
            .field("role", &self.role)
            .field("scopes", &self.scopes)
            .field("via", &self.via)
            .finish_non_exhaustive()
    }
}

impl AuthPrincipal {
    /// Anonymous caller. When auth is disabled the caller is treated as an
    /// administrator so existing single-operator installs keep their console.
    pub fn anonymous(admin_when_disabled: bool) -> Self {
        Self {
            authenticated: false,
            user_id: None,
            name: "anonymous".to_string(),
            role: if admin_when_disabled {
                UserRole::Admin
            } else {
                UserRole::Viewer
            },
            scopes: None,
            via: AuthVia::Anonymous,
            csrf: None,
            session_id: None,
        }
    }

    /// What this caller may read: admins and curators see every item, the
    /// rest only public, unembargoed ones. Auth-disabled callers are admins.
    pub fn access(&self) -> Access {
        Access::for_role(self.role)
    }

    /// Name written to audit rows. A signed-in caller is audited under its
    /// username. The single-operator caller (`auth.enabled = false`) is
    /// audited as [`SINGLE_OPERATOR`], an explicit placeholder, never as a
    /// real account.
    pub fn actor_name(&self) -> String {
        if self.authenticated {
            self.name.clone()
        } else if self.is_admin() {
            SINGLE_OPERATOR.to_string()
        } else {
            "anonymous".to_string()
        }
    }

    pub fn is_admin(&self) -> bool {
        self.role == UserRole::Admin
    }

    pub fn is_authenticated(&self) -> bool {
        self.authenticated
    }

    /// True when the caller's role and (for bearer tokens) scope allow the
    /// route. Sessions are limited by role alone; tokens are additionally
    /// limited by the scopes chosen when the token was issued.
    pub fn allows(&self, required: RequiredAccess) -> bool {
        if !self.authenticated {
            return false;
        }
        if role_rank(self.role) < role_rank(required.role()) {
            return false;
        }
        match &self.scopes {
            None => true,
            Some(scopes) => scope_allows(scopes, required.scope()),
        }
    }
}

/// Errors returned when checking whether a caller may edit an item.
#[derive(Debug, thiserror::Error)]
pub enum ItemEditError {
    #[error("only the uploader of this item or a curator may change it")]
    Forbidden,
    #[error(transparent)]
    Core(#[from] localwayback_core::CoreError),
}

/// Curators and admins (and the auth-disabled operator) may change any item.
/// An uploader with write access may change only an item they created.
pub fn may_edit_item(principal: &AuthPrincipal, owner: Option<&str>) -> bool {
    if principal.is_admin() || principal.allows(RequiredAccess::Curate) {
        return true;
    }
    if !principal.allows(RequiredAccess::Write) {
        return false;
    }
    match (owner, principal.user_id.as_deref()) {
        (Some(owner), Some(user)) => owner == user,
        _ => false,
    }
}

/// Shared item editor gate for the JSON API and the HTML forms.
pub async fn require_item_editor(
    pool: &AnyPool,
    principal: &AuthPrincipal,
    id: &str,
) -> Result<(), ItemEditError> {
    if principal.is_admin() || principal.allows(RequiredAccess::Curate) {
        return Ok(());
    }
    if !principal.allows(RequiredAccess::Write) {
        return Err(ItemEditError::Forbidden);
    }
    let owner = items::created_by(pool, id).await?;
    if may_edit_item(principal, owner.as_deref()) {
        Ok(())
    } else {
        Err(ItemEditError::Forbidden)
    }
}

fn role_rank(role: UserRole) -> u8 {
    match role {
        UserRole::Viewer => 1,
        UserRole::Uploader => 2,
        UserRole::Curator => 3,
        UserRole::Admin => 4,
    }
}

fn scope_allows(scopes: &[String], required: &str) -> bool {
    scopes.iter().any(|scope| match scope.as_str() {
        "admin" => true,
        "write" => matches!(required, "read" | "write"),
        "read" => required == "read",
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn principal(role: UserRole, scopes: Option<Vec<&str>>) -> AuthPrincipal {
        AuthPrincipal {
            authenticated: true,
            user_id: Some("u".to_string()),
            name: "u".to_string(),
            role,
            scopes: scopes.map(|values| values.into_iter().map(str::to_string).collect()),
            via: AuthVia::Bearer,
            csrf: None,
            session_id: None,
        }
    }

    #[test]
    fn roles_gate_access() {
        assert!(!principal(UserRole::Viewer, None).allows(RequiredAccess::Write));
        assert!(principal(UserRole::Uploader, None).allows(RequiredAccess::Write));
        assert!(!principal(UserRole::Curator, None).allows(RequiredAccess::Admin));
        assert!(principal(UserRole::Admin, None).allows(RequiredAccess::Admin));
    }

    #[test]
    fn curate_needs_curator_and_write_scope() {
        assert!(!principal(UserRole::Uploader, None).allows(RequiredAccess::Curate));
        assert!(principal(UserRole::Curator, None).allows(RequiredAccess::Curate));
        assert!(principal(UserRole::Admin, None).allows(RequiredAccess::Curate));
        assert!(!principal(UserRole::Curator, Some(vec!["read"])).allows(RequiredAccess::Curate));
        assert!(principal(UserRole::Curator, Some(vec!["write"])).allows(RequiredAccess::Curate));
    }

    #[test]
    fn access_and_actor_follow_the_caller() {
        assert!(principal(UserRole::Admin, None).access().is_privileged());
        assert!(!principal(UserRole::Uploader, None).access().is_privileged());
        assert_eq!(principal(UserRole::Admin, None).actor_name(), "u");
        assert_eq!(AuthPrincipal::anonymous(true).actor_name(), SINGLE_OPERATOR);
        assert!(AuthPrincipal::anonymous(true).access().is_privileged());
        assert_eq!(AuthPrincipal::anonymous(false).actor_name(), "anonymous");
        assert!(!AuthPrincipal::anonymous(false).access().is_privileged());
    }

    #[test]
    fn scopes_cap_an_admin_token() {
        let token = principal(UserRole::Admin, Some(vec!["read"]));
        assert!(token.allows(RequiredAccess::Read));
        assert!(!token.allows(RequiredAccess::Write));
        assert!(!token.allows(RequiredAccess::Admin));
    }

    #[test]
    fn debug_omits_csrf() {
        let mut p = principal(UserRole::Admin, None);
        p.csrf = Some("secret-csrf".to_string());
        assert!(!format!("{p:?}").contains("secret-csrf"));
    }
}
