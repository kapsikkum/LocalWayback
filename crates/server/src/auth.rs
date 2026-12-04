//! Authentication placeholder.
//!
//! Phase 2 runs with `auth.enabled = false` only (enforced by config
//! validation) and logs a startup warning. Mutating routes are deliberately
//! shaped so an auth middleware can be layered here in Phase 3 without changing
//! handlers: this middleware resolves a principal into request extensions.

use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;

#[derive(Debug, Clone)]
pub struct AuthPrincipal {
    pub authenticated: bool,
    pub name: String,
}

/// Resolve the caller. In Phase 2 every request is anonymous; Phase 3 replaces
/// this with cookie sessions / bearer tokens.
pub async fn placeholder(mut request: Request, next: Next) -> Response {
    // This middleware is the Phase 3 attachment point. Until then every caller
    // is anonymous, and config validation refuses `auth.enabled = true`.
    request.extensions_mut().insert(AuthPrincipal {
        authenticated: false,
        name: "anonymous".to_string(),
    });
    next.run(request).await
}
