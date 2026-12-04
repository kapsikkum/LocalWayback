//! Login, logout and authentication status pages.

use std::sync::Arc;

use askama::Template;
use axum::Router;
use axum::extract::{Extension, Form, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use localwayback_app::AppState;
use localwayback_auth::cookie::{clear_cookies, csrf_cookie, session_cookie};
use localwayback_auth::{AuthPrincipal, AuthVia, PeerAddr, SESSION_COOKIE};
use serde::Deserialize;

use crate::web::theme;

#[derive(Debug, Default, Deserialize)]
struct LoginQuery {
    next: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LoginForm {
    username: String,
    password: String,
    #[serde(default)]
    next: Option<String>,
}

#[derive(Template)]
#[template(path = "auth/login.html")]
struct LoginPage {
    theme: &'static str,
    nav: &'static str,
    next: String,
    username: String,
    error: Option<String>,
}

#[derive(Template)]
#[template(path = "auth/error.html")]
struct StatusPage {
    theme: &'static str,
    nav: &'static str,
    status: u16,
    title: &'static str,
    detail: String,
}

/// The `/login` and `/logout` routes.
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/login", get(login_page).post(login_submit))
        .route("/logout", post(logout))
}

fn render<T: Template>(template: T, status: StatusCode) -> Response {
    match template.render() {
        Ok(body) => {
            let mut response = Html(body).into_response();
            *response.status_mut() = status;
            response
        }
        Err(err) => {
            tracing::error!(error = %err, "auth template rendering failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "template rendering failed\n",
            )
                .into_response()
        }
    }
}

fn login_view(
    headers: &HeaderMap,
    next: &str,
    username: &str,
    error: Option<String>,
    status: StatusCode,
) -> Response {
    render(
        LoginPage {
            theme: theme::resolve(headers, None),
            nav: "",
            next: next.to_string(),
            username: username.to_string(),
            error,
        },
        status,
    )
}

/// Render a chrome-bearing 401/403/other status page. The server middleware
/// calls this for browser requests that fail authentication.
pub fn render_error(
    headers: &HeaderMap,
    status: StatusCode,
    title: &'static str,
    detail: impl Into<String>,
) -> Response {
    render(
        StatusPage {
            theme: theme::resolve(headers, None),
            nav: "",
            status: status.as_u16(),
            title,
            detail: detail.into(),
        },
        status,
    )
}

async fn login_page(
    _state: State<Arc<AppState>>,
    headers: HeaderMap,
    principal: Option<Extension<AuthPrincipal>>,
    Query(query): Query<LoginQuery>,
) -> Response {
    let next = sanitize_next(query.next.as_deref());
    if principal
        .as_ref()
        .is_some_and(|Extension(principal)| principal.authenticated)
    {
        return Redirect::to(&next).into_response();
    }
    login_view(&headers, &next, "", None, StatusCode::OK)
}

async fn login_submit(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    peer: Option<Extension<PeerAddr>>,
    Form(form): Form<LoginForm>,
) -> Response {
    let next = sanitize_next(form.next.as_deref());
    let ip = peer.map(|Extension(PeerAddr(addr))| addr);
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok());

    match state
        .auth
        .login(&form.username, &form.password, ip, user_agent)
        .await
    {
        Ok(login) => {
            let max_age =
                ((login.session.expires_at - localwayback_core::ids::now_ms()) / 1000).max(1);
            let secure = state.auth.secure_cookies();
            let mut response = Redirect::to(&next).into_response();
            append_cookie(
                &mut response,
                session_cookie(&login.session.token, max_age, secure),
            );
            append_cookie(
                &mut response,
                csrf_cookie(&login.session.csrf, max_age, secure),
            );
            response
        }
        Err(localwayback_auth::AuthError::RateLimited) => {
            let retry = "Too many attempts from this address. Wait a minute and try again.";
            login_view(
                &headers,
                &next,
                &form.username,
                Some(retry.to_string()),
                StatusCode::TOO_MANY_REQUESTS,
            )
        }
        Err(localwayback_auth::AuthError::AuthDisabled) => login_view(
            &headers,
            &next,
            &form.username,
            Some("Authentication is disabled on this deployment.".to_string()),
            StatusCode::BAD_REQUEST,
        ),
        Err(err) => {
            // Never include the supplied password or a hash in the response.
            tracing::info!(error = %err, user = %form.username, "login failed");
            login_view(
                &headers,
                &next,
                &form.username,
                Some("Username or password is incorrect.".to_string()),
                StatusCode::UNAUTHORIZED,
            )
        }
    }
}

async fn logout(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(token) = localwayback_auth::cookie::cookie_value(&headers, SESSION_COOKIE)
        && let Err(err) = state.auth.logout(&token).await
    {
        tracing::warn!(error = %err, "could not delete session");
    }
    let mut response = Redirect::to("/").into_response();
    for cookie in clear_cookies(state.auth.secure_cookies()) {
        append_cookie(&mut response, cookie);
    }
    response
}

fn append_cookie(response: &mut Response, cookie: String) {
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
}

/// True for a same-origin absolute path that is safe to put in a `Location`
/// header: it starts with one `/`, has no backslash (browsers treat `/\` as
/// `//`) and no control characters (which `Location` cannot carry).
pub fn is_local_path(value: &str) -> bool {
    value.starts_with('/')
        && !value.starts_with("//")
        && !value.contains('\\')
        && !value.chars().any(char::is_control)
}

/// Only allow same-origin absolute paths as a post-login destination.
fn sanitize_next(next: Option<&str>) -> String {
    match next {
        Some(next) if is_local_path(next) => next.to_string(),
        _ => "/".to_string(),
    }
}

/// True for a principal resolved from a cookie session.
pub fn cookie_session(principal: &AuthPrincipal) -> bool {
    principal.via == AuthVia::Session
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_is_same_origin_only() {
        assert_eq!(sanitize_next(Some("/admin")), "/admin");
        assert_eq!(sanitize_next(Some("//evil.example")), "/");
        assert_eq!(sanitize_next(Some("https://evil.example")), "/");
        assert_eq!(sanitize_next(Some("/x\\y")), "/");
        assert_eq!(sanitize_next(Some("/\\evil.example")), "/");
        assert_eq!(sanitize_next(Some("/ok\r\nSet-Cookie: x=1")), "/");
        assert_eq!(sanitize_next(None), "/");
    }
}
