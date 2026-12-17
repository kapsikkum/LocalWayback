//! Authentication primitives for LocalWayback.
//!
//! The crate is deliberately free of HTTP routing: it owns password hashing,
//! session and API-token storage, the resolved principal type and the login
//! rate limiter. The server crate mounts the middleware and the UI crate owns
//! the HTML forms, so both share exactly one implementation of each check.

pub mod cookie;
pub mod limiter;
pub mod password;
pub mod peer;
pub mod principal;
pub mod service;
pub mod session;
pub mod token;
pub mod viewer;

pub use limiter::LoginLimiter;
pub use password::{
    HashedPassword, MIN_PASSWORD_LENGTH, hash_password, verify_dummy, verify_password,
};
pub use peer::PeerAddr;
pub use principal::{
    AuthPrincipal, AuthVia, ItemEditError, RequiredAccess, SINGLE_OPERATOR, may_edit_item,
    require_item_editor,
};
pub use service::{AuthError, AuthService, CreatedLogin};
pub use session::{
    CSRF_COOKIE, CreatedSession, SESSION_COOKIE, SessionSummary, SessionUser, create_session,
    delete_other_sessions, delete_session, delete_session_by_id, delete_sessions_for_user,
    list_sessions,
};
pub use token::{
    CreatedToken, TokenUser, create_token, revoke_owned_token, revoke_token, token_hash,
};
pub use viewer::{Caller, Viewer};

/// Result alias for authentication operations.
pub type Result<T> = std::result::Result<T, AuthError>;
