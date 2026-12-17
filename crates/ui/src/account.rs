//! Self-service account page: appearance, password, API tokens and sessions.
//!
//! Mounted outside the admin gate. Authentication is enforced by the server
//! middleware; with `auth.enabled = false` the page still offers the theme
//! preference and explains that single-operator mode has no profile.

use std::sync::Arc;

use askama::Template;
use axum::Form;
use axum::Router;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use localwayback_app::AppState;
use localwayback_auth::{AuthPrincipal, MIN_PASSWORD_LENGTH, SessionSummary, list_sessions};
use localwayback_core::repos::users;
use serde::Deserialize;

use crate::view::format_datetime;
use crate::web::theme;

/// The account, preferences redirect, and self-service mutations.
pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/account", get(account))
        .route("/account/theme", post(save_theme))
        .route("/account/password", post(change_password))
        .route("/account/tokens", post(create_token))
        .route("/account/tokens/{id}/delete", post(revoke_token))
        .route(
            "/account/sessions/logout-others",
            post(logout_other_sessions),
        )
        .route(
            "/preferences",
            get(preferences_redirect).post(preferences_redirect),
        )
        .with_state(state)
}

#[derive(Debug, Default, Deserialize)]
struct AccountQuery {
    ok: Option<String>,
    theme: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ThemeForm {
    theme: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PasswordForm {
    current_password: String,
    new_password: String,
    confirm_password: String,
}

#[derive(Debug, Deserialize)]
struct TokenForm {
    name: String,
    #[serde(default)]
    scope_read: Option<String>,
    #[serde(default)]
    scope_write: Option<String>,
}

#[derive(Template)]
#[template(path = "account/index.html")]
struct AccountPage {
    theme: &'static str,
    nav: &'static str,
    auth_enabled: bool,
    choice: &'static str,
    username: String,
    role: String,
    message: Option<String>,
    error: Option<String>,
    tokens: Vec<TokenView>,
    new_token: Option<NewTokenView>,
    sessions: Vec<SessionView>,
    can_logout_others: bool,
}

struct TokenView {
    id: String,
    name: String,
    scopes: String,
    created: String,
    last_used: String,
    expires: String,
}

struct NewTokenView {
    name: String,
    token: String,
    scopes: String,
}

struct SessionView {
    current: bool,
    ip: String,
    user_agent: String,
    created: String,
    last_seen: String,
    expires: String,
}

fn render<T: Template>(template: T, status: StatusCode) -> Response {
    match template.render() {
        Ok(body) => {
            let mut response = Html(body).into_response();
            *response.status_mut() = status;
            response
        }
        Err(err) => {
            tracing::error!(error = %err, "account template rendering failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "template rendering failed\n",
            )
                .into_response()
        }
    }
}

fn signed_in(principal: Option<&AuthPrincipal>) -> Option<&AuthPrincipal> {
    principal.filter(|principal| principal.authenticated && principal.user_id.is_some())
}

fn deny(state: &AppState, headers: &HeaderMap) -> Response {
    if state.auth.enabled() {
        crate::auth::render_error(
            headers,
            StatusCode::UNAUTHORIZED,
            "Authentication required",
            "sign in to manage your account",
        )
    } else {
        Redirect::to("/account").into_response()
    }
}

fn flash_message(code: Option<&str>) -> Option<String> {
    match code {
        Some("password") => Some("Password changed.".to_string()),
        Some("token") => Some("API token revoked.".to_string()),
        Some("sessions") => Some("Other sessions have been logged out.".to_string()),
        _ => None,
    }
}

async fn account(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    principal: Option<Extension<AuthPrincipal>>,
    Query(query): Query<AccountQuery>,
) -> Response {
    let principal = principal.as_ref().map(|Extension(principal)| principal);
    render_account(
        &state,
        &headers,
        principal,
        query.theme.as_deref(),
        StatusCode::OK,
        flash_message(query.ok.as_deref()),
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn render_account(
    state: &AppState,
    headers: &HeaderMap,
    principal: Option<&AuthPrincipal>,
    requested_theme: Option<&str>,
    status: StatusCode,
    message: Option<String>,
    error: Option<String>,
    new_token: Option<NewTokenView>,
) -> Response {
    let auth_enabled = state.auth.enabled();
    let signed = signed_in(principal);
    let username = signed
        .map(|principal| principal.name.clone())
        .unwrap_or_default();
    let role = signed
        .map(|principal| principal.role.as_str().to_string())
        .unwrap_or_default();
    let choice = match requested_theme {
        Some("light") => "light",
        Some("dark") => "dark",
        _ => theme::resolve_choice(headers),
    };

    let mut tokens = Vec::new();
    let mut sessions = Vec::new();
    let mut can_logout_others = false;
    if auth_enabled
        && let Some(principal) = signed
        && let Some(user_id) = principal.user_id.as_deref()
    {
        match localwayback_admin::users::list_tokens(&state.pool, user_id).await {
            Ok(rows) => {
                tokens = rows
                    .into_iter()
                    .map(|token| TokenView {
                        id: token.id,
                        name: token.name,
                        scopes: token.scopes.join(", "),
                        created: format_datetime(token.created_at),
                        last_used: token
                            .last_used_at
                            .map(format_datetime)
                            .unwrap_or_else(|| "never".to_string()),
                        expires: token
                            .expires_at
                            .map(format_datetime)
                            .unwrap_or_else(|| "never".to_string()),
                    })
                    .collect();
            }
            Err(err) => {
                tracing::error!(error = %err, "could not list own API tokens");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "account data unavailable\n",
                )
                    .into_response();
            }
        }
        let now = localwayback_core::ids::now_ms();
        match list_sessions(&state.pool, user_id, now, state.auth.idle_duration()).await {
            Ok(rows) => {
                let current = principal.session_id.as_deref();
                let count = rows.len();
                sessions = rows
                    .into_iter()
                    .map(|session| session_view(session, current))
                    .collect();
                can_logout_others = current.is_some() && count > 1;
            }
            Err(err) => {
                tracing::error!(error = %err, "could not list own sessions");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "account data unavailable\n",
                )
                    .into_response();
            }
        }
    }

    render(
        AccountPage {
            theme: theme::resolve(headers, requested_theme),
            nav: "account",
            auth_enabled,
            choice,
            username,
            role,
            message,
            error,
            tokens,
            new_token,
            sessions,
            can_logout_others,
        },
        status,
    )
}

fn session_view(session: SessionSummary, current: Option<&str>) -> SessionView {
    SessionView {
        current: current == Some(session.id.as_str()),
        ip: session.ip.unwrap_or_else(|| "unknown".to_string()),
        user_agent: session.user_agent.unwrap_or_else(|| "unknown".to_string()),
        created: format_datetime(session.created_at),
        last_seen: format_datetime(session.last_seen_at),
        expires: format_datetime(session.expires_at),
    }
}

async fn error_page(
    state: &AppState,
    headers: &HeaderMap,
    principal: Option<&AuthPrincipal>,
    message: impl Into<String>,
) -> Response {
    render_account(
        state,
        headers,
        principal,
        None,
        StatusCode::BAD_REQUEST,
        None,
        Some(message.into()),
        None,
    )
    .await
}

async fn preferences_redirect() -> Response {
    Redirect::to("/account").into_response()
}

async fn save_theme(State(state): State<Arc<AppState>>, Form(form): Form<ThemeForm>) -> Response {
    let choice = match form.theme.as_deref() {
        Some("light") => "light",
        Some("dark") => "dark",
        _ => "system",
    };
    let mut cookie = format!("lw_theme={choice}; Path=/; Max-Age=31536000; SameSite=Lax");
    if state.auth.secure_cookies() {
        cookie.push_str("; Secure");
    }
    let mut response = Redirect::to("/account").into_response();
    match HeaderValue::from_str(&cookie) {
        Ok(value) => {
            response.headers_mut().insert(header::SET_COOKIE, value);
        }
        Err(err) => {
            tracing::error!(error = %err, "could not build theme cookie");
        }
    }
    response
}

async fn change_password(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    principal: Option<Extension<AuthPrincipal>>,
    Form(form): Form<PasswordForm>,
) -> Response {
    let principal = principal.as_ref().map(|Extension(principal)| principal);
    let Some(principal) = signed_in(principal) else {
        return deny(&state, &headers);
    };
    let Some(user_id) = principal.user_id.as_deref() else {
        return deny(&state, &headers);
    };
    if form.new_password != form.confirm_password {
        return error_page(
            &state,
            &headers,
            Some(principal),
            "New passwords do not match.",
        )
        .await;
    }
    if form.new_password.chars().count() < MIN_PASSWORD_LENGTH {
        return error_page(
            &state,
            &headers,
            Some(principal),
            format!("Password must be at least {MIN_PASSWORD_LENGTH} characters."),
        )
        .await;
    }
    let user = match users::get(&state.pool, user_id).await {
        Ok(Some(user)) => user,
        Ok(None) => return deny(&state, &headers),
        Err(err) => {
            tracing::error!(error = %err, "could not load account for password change");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "account data unavailable\n",
            )
                .into_response();
        }
    };
    let stored = user.password_hash.clone().unwrap_or_default();
    if stored.is_empty() {
        return error_page(
            &state,
            &headers,
            Some(principal),
            "This account has no password set.",
        )
        .await;
    }
    let candidate = form.current_password.clone();
    let valid = tokio::task::spawn_blocking(move || {
        localwayback_auth::verify_password(&candidate, &stored)
    })
    .await
    .unwrap_or(false);
    if !valid {
        return error_page(
            &state,
            &headers,
            Some(principal),
            "Current password is incorrect.",
        )
        .await;
    }
    let hash = match state.auth.hash_password(&form.new_password) {
        Ok(hash) => hash,
        Err(err) => {
            tracing::warn!(error = %err, "password hash failed");
            return error_page(&state, &headers, Some(principal), err.to_string()).await;
        }
    };
    if let Err(err) = users::set_password(&state.pool, &user.username, &hash).await {
        tracing::error!(error = %err, "could not update password");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "account data unavailable\n",
        )
            .into_response();
    }
    Redirect::to("/account?ok=password").into_response()
}

async fn create_token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    principal: Option<Extension<AuthPrincipal>>,
    Form(form): Form<TokenForm>,
) -> Response {
    let principal = principal.as_ref().map(|Extension(principal)| principal);
    let Some(principal) = signed_in(principal) else {
        return deny(&state, &headers);
    };
    let Some(user_id) = principal.user_id.clone() else {
        return deny(&state, &headers);
    };
    let name = form.name.trim().to_string();
    if name.is_empty() {
        return error_page(
            &state,
            &headers,
            Some(principal),
            "Token name must not be empty.",
        )
        .await;
    }
    if name.chars().count() > 128 {
        return error_page(
            &state,
            &headers,
            Some(principal),
            "Token name must be at most 128 characters.",
        )
        .await;
    }
    let mut scopes = Vec::new();
    if form.scope_read.is_some() {
        scopes.push("read".to_string());
    }
    if form.scope_write.is_some() {
        scopes.push("write".to_string());
    }
    if scopes.is_empty() {
        scopes.push("read".to_string());
    }
    match state
        .auth
        .create_token(&user_id, &name, &scopes, None)
        .await
    {
        Ok(created) => {
            let new_token = NewTokenView {
                name,
                token: created.token,
                scopes: created.scopes.join(", "),
            };
            render_account(
                &state,
                &headers,
                Some(principal),
                None,
                StatusCode::OK,
                None,
                None,
                Some(new_token),
            )
            .await
        }
        Err(err) => {
            let message = match &err {
                localwayback_auth::AuthError::InvalidInput(message) => message.clone(),
                _ => {
                    tracing::error!(error = %err, "could not create API token");
                    "The token could not be created.".to_string()
                }
            };
            error_page(&state, &headers, Some(principal), message).await
        }
    }
}

async fn revoke_token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    principal: Option<Extension<AuthPrincipal>>,
    Path(id): Path<String>,
) -> Response {
    let principal = principal.as_ref().map(|Extension(principal)| principal);
    let Some(principal) = signed_in(principal) else {
        return deny(&state, &headers);
    };
    let Some(user_id) = principal.user_id.as_deref() else {
        return deny(&state, &headers);
    };
    match localwayback_auth::revoke_owned_token(&state.pool, user_id, &id).await {
        Ok(_) => Redirect::to("/account?ok=token").into_response(),
        Err(err) => {
            tracing::error!(error = %err, "could not revoke API token");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "account data unavailable\n",
            )
                .into_response()
        }
    }
}

async fn logout_other_sessions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    principal: Option<Extension<AuthPrincipal>>,
) -> Response {
    let principal = principal.as_ref().map(|Extension(principal)| principal);
    let Some(principal) = signed_in(principal) else {
        return deny(&state, &headers);
    };
    let Some(user_id) = principal.user_id.as_deref() else {
        return deny(&state, &headers);
    };
    let Some(session_id) = principal.session_id.as_deref() else {
        return Redirect::to("/account").into_response();
    };
    match localwayback_auth::delete_other_sessions(&state.pool, user_id, session_id).await {
        Ok(_) => Redirect::to("/account?ok=sessions").into_response(),
        Err(err) => {
            tracing::error!(error = %err, "could not log out other sessions");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "account data unavailable\n",
            )
                .into_response()
        }
    }
}
