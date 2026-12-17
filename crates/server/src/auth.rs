//! Authentication middleware and HTML chrome injection.
//!
//! The policy is intentionally small and explicit:
//!
//! * Public reads stay public when `server.public_read = true`.
//! * Every mutation needs `uploader` or better (and a `write` scope for tokens).
//! * Editing or deleting an existing item or collection needs `curator` or
//!   better: items carry no owner, so an uploader cannot edit "their own".
//! * `/admin` and `/api/v1/admin` need `admin` (and an `admin` scope for tokens).
//! * Cookie-authenticated mutations need a double-submit CSRF token; bearer
//!   requests are exempt because browsers never attach them implicitly.
//! * With `auth.enabled = false` every caller is the single-operator admin,
//!   which config validation only permits on a loopback bind.

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use localwayback_admin::Actor;
use localwayback_app::AppState;
use localwayback_auth::cookie::{clear_cookies, cookie_value};
use localwayback_auth::{AuthVia, CSRF_COOKIE, RequiredAccess, SESSION_COOKIE};
use serde_json::json;

/// Re-export so the server API and tests can name the caller.
pub use localwayback_auth::AuthPrincipal;
pub use localwayback_auth::AuthPrincipal as Principal;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Need {
    Public,
    Read,
    Auth,
    Write,
    Curate,
    Admin,
}

pub async fn middleware(
    State(state): State<Arc<AppState>>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_string();
    // /oai is a machine-readable metadata surface and accepts bearer tokens
    // like the JSON API; ordinary HTML routes use the session cookie.
    let api = path.starts_with("/api/") || path == "/oai" || path == "/metrics";
    let method = request.method().clone();
    let headers = request.headers().clone();

    if !state.auth.enabled() {
        let principal = AuthPrincipal::anonymous(true);
        request
            .extensions_mut()
            .insert(Actor(principal.actor_name()));
        request.extensions_mut().insert(principal.clone());
        let response = next.run(request).await;
        return with_principal(response, principal);
    }

    let mut clear_session = false;
    let principal = if api && let Some(bearer) = bearer_token(&headers) {
        match state.auth.authenticate_bearer(&bearer).await {
            Ok(Some(principal)) => principal,
            Ok(None) => {
                return attach(
                    error_response(
                        &headers,
                        &path,
                        StatusCode::UNAUTHORIZED,
                        status_title(StatusCode::UNAUTHORIZED),
                        "Bearer token is invalid or expired",
                        AuthPrincipal::anonymous(false),
                        false,
                        state.auth.secure_cookies(),
                    ),
                    AuthPrincipal::anonymous(false),
                );
            }
            Err(err) => {
                tracing::error!(error = %err, "bearer token lookup failed");
                return attach(
                    error_response(
                        &headers,
                        &path,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        status_title(StatusCode::INTERNAL_SERVER_ERROR),
                        "token lookup failed",
                        AuthPrincipal::anonymous(false),
                        false,
                        state.auth.secure_cookies(),
                    ),
                    AuthPrincipal::anonymous(false),
                );
            }
        }
    } else if let Some(raw) = cookie_value(&headers, SESSION_COOKIE) {
        match state.auth.authenticate_cookie(&raw).await {
            Ok(Some(principal)) => principal,
            Ok(None) => {
                clear_session = true;
                AuthPrincipal::anonymous(false)
            }
            Err(err) => {
                tracing::error!(error = %err, "session lookup failed");
                AuthPrincipal::anonymous(false)
            }
        }
    } else {
        AuthPrincipal::anonymous(false)
    };

    let need = need_for(&path, &method);
    let allowed = match need {
        Need::Public => true,
        Need::Read => principal.authenticated || state.auth.public_read(),
        Need::Auth => principal.authenticated,
        Need::Write => principal.allows(RequiredAccess::Write),
        Need::Curate => principal.allows(RequiredAccess::Curate),
        Need::Admin => principal.allows(RequiredAccess::Admin),
    };

    if !allowed {
        let status = if principal.authenticated {
            StatusCode::FORBIDDEN
        } else {
            StatusCode::UNAUTHORIZED
        };
        let detail = if principal.authenticated {
            format!(
                "{} requires a role or token scope this account does not have",
                path
            )
        } else {
            "sign in to continue".to_string()
        };
        let response = error_response(
            &headers,
            &path,
            status,
            status_title(status),
            &detail,
            principal.clone(),
            clear_session,
            state.auth.secure_cookies(),
        );
        return attach(response, principal);
    }

    // Double-submit CSRF for cookie-authenticated mutations. Login is exempt
    // (there is no session yet) and bearer requests never need it.
    if is_mutation(&method)
        && path != "/api/v1/auth/login"
        && path != "/login"
        && path != "/preferences"
        && principal.via == AuthVia::Session
    {
        let (mut request, submitted) = read_form_csrf(
            request,
            usize::try_from(state.config.server.request_body_limit_bytes).unwrap_or(usize::MAX),
        )
        .await;
        let header_token = headers
            .get("x-csrf-token")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let cookie_token = cookie_value(&headers, CSRF_COOKIE);
        let expected = principal.csrf.clone().unwrap_or_default();
        let supplied = header_token.or(submitted).unwrap_or_default();
        let ok = !expected.is_empty()
            && cookie_token.as_deref() == Some(expected.as_str())
            && constant_time_eq(&supplied, &expected);
        if !ok {
            let response = error_response(
                &headers,
                &path,
                StatusCode::FORBIDDEN,
                status_title(StatusCode::FORBIDDEN),
                "CSRF token missing or invalid",
                principal.clone(),
                false,
                state.auth.secure_cookies(),
            );
            return attach(response, principal);
        }

        request
            .extensions_mut()
            .insert(Actor(principal.actor_name()));
        request.extensions_mut().insert(principal.clone());
        let response = next.run(request).await;
        return with_principal_maybe_clear(response, principal, clear_session, &state);
    }

    request
        .extensions_mut()
        .insert(Actor(principal.actor_name()));
    request.extensions_mut().insert(principal.clone());
    let mut response = next.run(request).await;
    if clear_session {
        for cookie in clear_cookies(state.auth.secure_cookies()) {
            if let Ok(value) = HeaderValue::from_str(&cookie) {
                response.headers_mut().append(header::SET_COOKIE, value);
            }
        }
    }
    with_principal(response, principal)
}

/// Signed-in JSON and HTML responses (token pages, admin tables, item
/// metadata a viewer may see but the public may not) are never stored by a
/// shared cache. Responses that chose their own policy keep it.
fn mark_no_store(response: &mut Response, principal: &AuthPrincipal) {
    if !principal.authenticated || response.headers().contains_key(header::CACHE_CONTROL) {
        return;
    }
    let cacheable_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value.starts_with("application/json")
                || value.starts_with("application/problem+json")
                || value.starts_with("text/html")
        })
        .unwrap_or(false);
    if cacheable_type {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
}

fn with_principal(mut response: Response, principal: AuthPrincipal) -> Response {
    mark_no_store(&mut response, &principal);
    response.extensions_mut().insert(principal);
    response
}

fn with_principal_maybe_clear(
    mut response: Response,
    principal: AuthPrincipal,
    clear_session: bool,
    state: &AppState,
) -> Response {
    if clear_session {
        for cookie in clear_cookies(state.auth.secure_cookies()) {
            if let Ok(value) = HeaderValue::from_str(&cookie) {
                response.headers_mut().append(header::SET_COOKIE, value);
            }
        }
    }
    mark_no_store(&mut response, &principal);
    response.extensions_mut().insert(principal);
    response
}

fn attach(response: Response, principal: AuthPrincipal) -> Response {
    with_principal(response, principal)
}

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let token = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))?;
    let token = token.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

fn is_mutation(method: &Method) -> bool {
    !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

fn need_for(path: &str, method: &Method) -> Need {
    if matches!(
        path,
        "/healthz" | "/readyz" | "/login" | "/logout" | "/api/v1/auth/login"
    ) || path.starts_with("/static/")
    {
        return Need::Public;
    }
    if path.starts_with("/api/v1/auth/") {
        return Need::Auth;
    }
    // Self-service account pages need a signed-in user; the theme cookie is
    // still settable from /account/theme.
    if path == "/account" || path.starts_with("/account/") {
        return Need::Auth;
    }
    // The old preferences URL is a bare redirect to /account.
    if path == "/preferences" || path.starts_with("/preferences/") {
        return Need::Public;
    }
    // Metrics can reveal storage topology and job counts; require an admin
    // session/token instead of leaving them world-readable on a public bind.
    if path == "/metrics"
        || path == "/admin"
        || path.starts_with("/admin/")
        || path == "/jobs"
        || path.starts_with("/jobs/")
        || path.starts_with("/api/v1/admin")
    {
        return Need::Admin;
    }
    if path == "/upload"
        || path.starts_with("/api/v1/uploads")
        || path == "/ingest"
        || path.starts_with("/ingest/")
    {
        return Need::Write;
    }
    if is_mutation(method) && needs_curator(path, method) {
        return Need::Curate;
    }
    // Saved searches are per-user data: any signed-in account may manage its
    // own rows, including read-only bearer tokens. Feeds authenticate with the
    // token in the URL, so they never require a session.
    if path.starts_with("/feeds/") {
        return Need::Public;
    }
    if path == "/search/saved" || path.starts_with("/search/saved/") {
        return Need::Auth;
    }
    if path.starts_with("/api/v1/saved-searches") {
        return Need::Auth;
    }
    if is_mutation(method) {
        return Need::Write;
    }
    Need::Read
}

/// Mutations of an existing item or collection. Creating one (`POST
/// /api/v1/items`, `POST /api/v1/collections`) stays an uploader action.
fn needs_curator(path: &str, method: &Method) -> bool {
    // PATCH and DELETE of one item are open to uploaders; the handler checks
    // that the caller created the item unless they are a curator or admin.
    if let Some(rest) = path.strip_prefix("/api/v1/items/") {
        if !rest.is_empty()
            && !rest.contains('/')
            && matches!(*method, Method::PATCH | Method::DELETE)
        {
            return false;
        }
        return !rest.is_empty();
    }
    if let Some(rest) = path.strip_prefix("/api/v1/collections/") {
        return !rest.is_empty() && matches!(*method, Method::PATCH | Method::DELETE);
    }
    // Reader UI collection edits, visibility changes and deletion mirror the
    // collection API: curators and admins only. Creating a collection stays a
    // writer action and is handled by the default Write rule.
    if path.starts_with("/collections/")
        && matches!(*method, Method::POST | Method::PATCH | Method::DELETE)
    {
        return true;
    }
    // Reader UI item pin/unpin mirror the curator-only API routes. Item edit
    // and delete stay uploader actions here because the handler checks owner.
    if let Some(rest) = path.strip_prefix("/items/") {
        if matches!(*method, Method::PATCH | Method::DELETE) {
            return false;
        }
        if *method == Method::POST {
            return rest.ends_with("/pin") || rest.ends_with("/unpin");
        }
    }
    false
}

fn status_title(status: StatusCode) -> &'static str {
    match status {
        StatusCode::UNAUTHORIZED => "Authentication required",
        StatusCode::FORBIDDEN => "Forbidden",
        StatusCode::TOO_MANY_REQUESTS => "Too many requests",
        _ => "Request failed",
    }
}

#[allow(clippy::too_many_arguments)] // one call site; a struct would obscure the mapping
fn error_response(
    request_headers: &HeaderMap,
    path: &str,
    status: StatusCode,
    title: &'static str,
    detail: &str,
    principal: AuthPrincipal,
    clear_session: bool,
    secure: bool,
) -> Response {
    let mut response = if path.starts_with("/api/") {
        let payload = json!({
            "type": "about:blank",
            "title": title,
            "status": status.as_u16(),
            "detail": detail,
        });
        (
            status,
            [(header::CONTENT_TYPE, "application/problem+json")],
            axum::Json(payload),
        )
            .into_response()
    } else {
        localwayback_ui::auth::render_error(request_headers, status, title, detail)
    };
    if status == StatusCode::UNAUTHORIZED {
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer realm=\"localwayback\""),
        );
    }
    if clear_session {
        for cookie in clear_cookies(secure) {
            if let Ok(value) = HeaderValue::from_str(&cookie) {
                response.headers_mut().append(header::SET_COOKIE, value);
            }
        }
    }
    response.extensions_mut().insert(principal);
    response
}

/// Read a urlencoded or multipart body to find `csrf_token`, then rebuild the
/// request. The hidden field is injected into every form by [`chrome`]; upload
/// bodies are bounded by `server.request_body_limit_bytes`.
async fn read_form_csrf(request: Request, limit: usize) -> (Request, Option<String>) {
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let urlencoded = content_type.starts_with("application/x-www-form-urlencoded");
    let multipart = content_type.starts_with("multipart/form-data");
    if !urlencoded && !multipart {
        return (request, None);
    }

    let (parts, body) = request.into_parts();
    let bytes = match to_bytes(body, limit).await {
        Ok(bytes) => bytes,
        Err(_) => return (Request::from_parts(parts, Body::empty()), None),
    };
    let token = if urlencoded {
        String::from_utf8_lossy(&bytes).split('&').find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            if key == "csrf_token" {
                Some(percent_decode(value))
            } else {
                None
            }
        })
    } else {
        multipart_csrf(&bytes)
    };
    (Request::from_parts(parts, Body::from(bytes)), token)
}

/// Find the injected hidden field without pulling in a multipart parser.
fn multipart_csrf(bytes: &[u8]) -> Option<String> {
    let marker: &[u8] = b"name=\"csrf_token\"";
    let crlf2: &[u8] = b"\r\n\r\n";
    let lf2: &[u8] = b"\n\n";
    let crlf: &[u8] = b"\r\n";
    let start = bytes
        .windows(marker.len())
        .position(|window| window == marker)?;
    let rest = &bytes[start + marker.len()..];
    let value_start = rest
        .windows(crlf2.len())
        .position(|window| window == crlf2)
        .map(|index| index + crlf2.len())
        .or_else(|| {
            rest.windows(lf2.len())
                .position(|window| window == lf2)
                .map(|index| index + lf2.len())
        })?;
    let value = &rest[value_start..];
    let end = value
        .windows(crlf.len())
        .position(|window| window == crlf)
        .or_else(|| value.iter().position(|byte| *byte == b'\n'))
        .unwrap_or(value.len());
    String::from_utf8(value[..end].to_vec()).ok()
}

fn percent_decode(value: &str) -> String {
    let value = value.replace('+', " ");
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(pair) = std::str::from_utf8(&bytes[index + 1..index + 3])
            && let Ok(byte) = u8::from_str_radix(pair, 16)
        {
            out.push(byte);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.bytes()
        .zip(right.bytes())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

/// Inject login/logout chrome, the admin link and CSRF fields into rendered
/// HTML. Responses are small server-rendered pages, so buffering is cheap.
pub async fn chrome(State(state): State<Arc<AppState>>, request: Request, next: Next) -> Response {
    let path = request.uri().path().to_string();
    let response = next.run(request).await;
    let torrent_nav = if state.config.torrents.enabled {
        "<a href=\"/torrents\"><svg class=\"i\"><use href=\"#i-network\"/></svg><span>Torrents</span></a>"
    } else {
        ""
    };
    let Some(principal) = response.extensions().get::<AuthPrincipal>().cloned() else {
        return response;
    };
    let is_html = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/html"));
    if !is_html {
        return response;
    }

    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = to_bytes(body, 64 * 1024 * 1024).await else {
        return Response::from_parts(parts, Body::empty());
    };
    let Ok(mut html) = String::from_utf8(bytes.to_vec()) else {
        return Response::from_parts(parts, Body::from(bytes));
    };

    html = html.replace("<!--torrent-nav-->", torrent_nav);
    html = html.replace(
        "<!--auth-head-->",
        &auth_head_fragment(&principal, state.auth.enabled()),
    );
    html = html.replace(
        "<!--auth-admin-nav-->",
        &admin_nav_fragment(&principal, &path),
    );
    html = html.replace(
        "<!--auth-subnav-admin-->",
        &subnav_admin_fragment(&principal, &path),
    );
    if principal.via == AuthVia::Session
        && let Some(csrf) = principal.csrf.as_deref()
    {
        html = inject_csrf(&html, csrf);
    }

    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(html))
}

fn auth_head_fragment(principal: &AuthPrincipal, auth_enabled: bool) -> String {
    if principal.authenticated {
        let name = escape_html(&principal.name);
        let role = escape_html(principal.role.as_str());
        let admin = if principal.is_admin() {
            "<a href=\"/admin\"><svg class=\"i\"><use href=\"#i-dash\"/></svg>Admin</a>"
        } else {
            ""
        };
        format!(
            "<details class=\"menu menu-user\"><summary class=\"head-user\" title=\"{role}\" aria-label=\"Account menu for {name}\"><svg class=\"i\"><use href=\"#i-user\"/></svg><span class=\"who\">{name}</span><svg class=\"i\" aria-hidden=\"true\"><use href=\"#i-chev-d\"/></svg></summary><div class=\"menu-list\"><a href=\"/account\"><svg class=\"i\"><use href=\"#i-user\"/></svg>Account</a>{admin}<div class=\"sep\"></div><form method=\"post\" action=\"/logout\"><button type=\"submit\"><svg class=\"i\"><use href=\"#i-lock\"/></svg>Log out</button></form></div></details>"
        )
    } else if auth_enabled {
        "<a class=\"head-user\" href=\"/login\"><svg class=\"i\"><use href=\"#i-lock\"/></svg><span class=\"who\">Log in</span></a>".to_string()
    } else {
        "<a class=\"head-user\" href=\"/account\"><svg class=\"i\"><use href=\"#i-user\"/></svg><span class=\"who\">Account</span></a>".to_string()
    }
}

fn admin_nav_fragment(principal: &AuthPrincipal, path: &str) -> String {
    if !principal.is_admin() {
        return String::new();
    }
    let current = if path == "/admin" || path.starts_with("/admin/") {
        " aria-current=\"page\""
    } else {
        ""
    };
    format!(
        "<a href=\"/admin\"{current}><svg class=\"i\"><use href=\"#i-dash\"/></svg><span>Admin</span></a>"
    )
}

fn subnav_admin_fragment(principal: &AuthPrincipal, path: &str) -> String {
    if !principal.is_admin() {
        return String::new();
    }
    let users_current = if path == "/admin/users" {
        " aria-current=\"page\""
    } else {
        ""
    };
    let takedown_current = if path == "/admin/takedowns" {
        " aria-current=\"page\""
    } else {
        ""
    };
    format!(
        "<a href=\"/admin/users\"{users_current}><svg class=\"i\"><use href=\"#i-users\"/></svg>Users and quotas</a>\
         <a href=\"/admin/takedowns\"{takedown_current}><svg class=\"i\"><use href=\"#i-lock\"/></svg>Takedowns</a>"
    )
}

/// Add a hidden CSRF field to every POST form so server-rendered forms work
/// without touching each template. The `method` attribute may appear anywhere
/// in the tag, so match on the whole opening tag rather than a fixed prefix.
fn inject_csrf(html: &str, csrf: &str) -> String {
    let field = format!(
        "<input type=\"hidden\" name=\"csrf_token\" value=\"{}\">",
        escape_html(csrf)
    );
    let mut out = String::with_capacity(html.len() + field.len());
    let mut rest = html;
    while let Some(index) = rest.find("<form") {
        let (before, after) = rest.split_at(index);
        out.push_str(before);
        let Some(end) = after.find('>') else {
            out.push_str(after);
            rest = "";
            break;
        };
        let tag = &after[..=end];
        out.push_str(tag);
        let boundary = after[5..].chars().next().is_some_and(char::is_whitespace);
        if boundary && is_post_form_tag(tag) {
            out.push_str(&field);
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn is_post_form_tag(tag: &str) -> bool {
    let lower = tag.to_ascii_lowercase();
    lower.contains("method=\"post\"")
        || lower.contains("method='post'")
        || lower.contains("method=post")
}

fn escape_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_routes() {
        assert_eq!(need_for("/", &Method::GET), Need::Read);
        assert_eq!(need_for("/api/v1/items", &Method::POST), Need::Write);
        assert_eq!(need_for("/admin/users", &Method::GET), Need::Admin);
        assert_eq!(need_for("/api/v1/admin/stats", &Method::GET), Need::Admin);
        assert_eq!(need_for("/login", &Method::POST), Need::Public);
        assert_eq!(need_for("/logout", &Method::POST), Need::Public);
        assert_eq!(need_for("/api/v1/auth/me", &Method::GET), Need::Auth);
        assert_eq!(need_for("/upload", &Method::GET), Need::Write);
    }

    #[test]
    fn editing_existing_items_needs_a_curator() {
        for path in [
            "/api/v1/items/01ABC/pin",
            "/api/v1/items/01ABC/tags",
            "/api/v1/items/01ABC/collections/c1",
        ] {
            assert_eq!(need_for(path, &Method::PATCH), Need::Curate, "{path}");
            assert_eq!(need_for(path, &Method::DELETE), Need::Curate, "{path}");
            assert_eq!(need_for(path, &Method::POST), Need::Curate, "{path}");
            assert_eq!(need_for(path, &Method::GET), Need::Read, "{path}");
        }
        // The item itself is editable by its uploader; the handler checks owner.
        assert_eq!(need_for("/api/v1/items/01ABC", &Method::PATCH), Need::Write);
        assert_eq!(
            need_for("/api/v1/items/01ABC", &Method::DELETE),
            Need::Write
        );
        assert_eq!(need_for("/api/v1/items/01ABC", &Method::GET), Need::Read);
        assert_eq!(need_for("/api/v1/items", &Method::POST), Need::Write);
        assert_eq!(need_for("/api/v1/collections", &Method::POST), Need::Write);
        assert_eq!(
            need_for("/api/v1/collections/c1", &Method::PATCH),
            Need::Curate
        );
        assert_eq!(
            need_for("/api/v1/collections/c1", &Method::DELETE),
            Need::Curate
        );
        assert_eq!(need_for("/api/v1/uploads/u1", &Method::PATCH), Need::Write);

        // Reader UI forms mirror the API: collection edits/deletes and item
        // pinning need a curator; collection creation and item edit/delete
        // stay writer actions (handlers enforce ownership/curation).
        assert_eq!(need_for("/collections", &Method::POST), Need::Write);
        for path in [
            "/collections/photos/edit",
            "/collections/photos/visibility",
            "/collections/photos/delete",
            "/items/01ABC/pin",
            "/items/01ABC/unpin",
        ] {
            assert_eq!(need_for(path, &Method::POST), Need::Curate, "{path}");
        }
        assert_eq!(need_for("/items/01ABC/edit", &Method::POST), Need::Write);
        assert_eq!(need_for("/items/01ABC/delete", &Method::POST), Need::Write);
    }

    #[test]
    fn injects_csrf_after_opening_form_tag() {
        let html = "<form method=\"post\" action=\"/x\"><button>go</button></form>";
        let out = inject_csrf(html, "abc");
        assert!(
            out.contains("<form method=\"post\" action=\"/x\"><input type=\"hidden\" name=\"csrf_token\" value=\"abc\">")
        );
    }

    #[test]
    fn injects_csrf_when_method_is_not_the_first_attribute() {
        let html = "<form class=\"stack\" method=\"post\" action=\"/x\">a</form>\
                    <form id=\"e\" action=\"/y\" method=\"post\">b</form>\
                    <form class=\"s\" action=\"/search\">c</form>";
        let out = inject_csrf(html, "abc");
        assert_eq!(out.matches("name=\"csrf_token\"").count(), 2);
        assert!(!out.contains("action=\"/search\"><input"));
    }

    #[test]
    fn account_needs_an_authenticated_user_and_preferences_redirects() {
        for path in [
            "/account",
            "/account/theme",
            "/account/password",
            "/account/tokens",
            "/account/tokens/t1/delete",
            "/account/sessions/logout-others",
        ] {
            assert_eq!(need_for(path, &Method::GET), Need::Auth, "{path} GET");
            assert_eq!(need_for(path, &Method::POST), Need::Auth, "{path} POST");
        }
        assert_eq!(need_for("/preferences", &Method::GET), Need::Public);
        assert_eq!(need_for("/preferences", &Method::POST), Need::Public);
        assert_eq!(need_for("/jobs", &Method::GET), Need::Admin);
        assert_eq!(need_for("/ingest", &Method::GET), Need::Write);
        for path in [
            "/ingest/ia",
            "/ingest/warc",
            "/ingest/files",
            "/ingest/folder",
            "/ingest/torrent",
        ] {
            assert_eq!(need_for(path, &Method::GET), Need::Write, "{path} GET");
            assert_eq!(need_for(path, &Method::POST), Need::Write, "{path} POST");
        }
    }

    #[test]
    fn header_shows_an_account_menu_or_login_link() {
        use localwayback_auth::AuthVia;
        use localwayback_core::domain::UserRole;

        let signed_in = |role| AuthPrincipal {
            authenticated: true,
            user_id: Some("u1".to_string()),
            name: "alice".to_string(),
            role,
            scopes: None,
            via: AuthVia::Session,
            csrf: Some("csrf".to_string()),
            session_id: Some("s1".to_string()),
        };
        let admin = auth_head_fragment(&signed_in(UserRole::Admin), true);
        assert!(admin.contains("class=\"menu menu-user\""), "{admin}");
        assert!(admin.contains("href=\"/account\""), "{admin}");
        assert!(admin.contains("href=\"/admin\""), "{admin}");
        assert!(admin.contains("action=\"/logout\""), "{admin}");
        assert!(!admin.contains("Preferences"), "{admin}");

        let viewer = auth_head_fragment(&signed_in(UserRole::Viewer), true);
        assert!(viewer.contains("href=\"/account\""), "{viewer}");
        assert!(!viewer.contains("href=\"/admin\""), "{viewer}");

        let disabled = auth_head_fragment(&AuthPrincipal::anonymous(true), false);
        assert!(disabled.contains("href=\"/account\""), "{disabled}");
        assert!(!disabled.contains("href=\"/login\""), "{disabled}");
        assert!(!disabled.contains("Log in"), "{disabled}");

        let anonymous = auth_head_fragment(&AuthPrincipal::anonymous(false), true);
        assert!(anonymous.contains("href=\"/login\""), "{anonymous}");
    }

    #[test]
    fn metrics_need_an_admin_and_oai_follows_public_read() {
        assert_eq!(need_for("/metrics", &Method::GET), Need::Admin);
        assert_eq!(need_for("/oai", &Method::GET), Need::Read);
        assert_eq!(need_for("/healthz", &Method::GET), Need::Public);
    }

    #[test]
    fn escapes_user_names() {
        assert_eq!(escape_html("<b>&"), "&lt;b&gt;&amp;");
    }
}
