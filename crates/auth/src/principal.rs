//! The resolved caller attached to every request.

use std::fmt;

use localwayback_core::domain::UserRole;
use serde::Serialize;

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
    Admin,
}

impl RequiredAccess {
    fn scope(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Admin => "admin",
        }
    }

    fn role(self) -> UserRole {
        match self {
            Self::Read => UserRole::Viewer,
            Self::Write => UserRole::Uploader,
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
