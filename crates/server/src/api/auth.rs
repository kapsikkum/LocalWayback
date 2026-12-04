//! JSON authentication endpoints under `/api/v1/auth`.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use localwayback_app::AppState;
use localwayback_auth::cookie::{clear_cookies, csrf_cookie, session_cookie};
use localwayback_auth::{AuthError, AuthPrincipal, PeerAddr, SESSION_COOKIE, cookie::cookie_value};
use serde::{Deserialize, Serialize};

use crate::api::ApiError;

#[derive(Debug, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Serialize)]
pub struct LoginResponse {
    pub user: AuthPrincipal,
    pub csrf_token: String,
    pub expires_at: i64,
}

#[derive(Debug, Serialize)]
pub struct MeResponse {
    pub authenticated: bool,
    pub user: AuthPrincipal,
}

pub async fn login(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    peer: Option<Extension<PeerAddr>>,
    Json(body): Json<LoginRequest>,
) -> Response {
    let ip = peer.map(|Extension(PeerAddr(addr))| addr);
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok());
    match state
        .auth
        .login(&body.username, &body.password, ip, user_agent)
        .await
    {
        Ok(login) => {
            let max_age =
                ((login.session.expires_at - localwayback_core::ids::now_ms()) / 1000).max(1);
            let secure = state.auth.secure_cookies();
            let mut response = Json(LoginResponse {
                user: login.principal,
                csrf_token: login.session.csrf.clone(),
                expires_at: login.session.expires_at,
            })
            .into_response();
            if let Ok(value) =
                HeaderValue::from_str(&session_cookie(&login.session.token, max_age, secure))
            {
                response.headers_mut().append(header::SET_COOKIE, value);
            }
            if let Ok(value) =
                HeaderValue::from_str(&csrf_cookie(&login.session.csrf, max_age, secure))
            {
                response.headers_mut().append(header::SET_COOKIE, value);
            }
            response
        }
        Err(AuthError::RateLimited) => ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "Too Many Requests",
            "too many login attempts; try again shortly",
        )
        .into_response(),
        Err(AuthError::AuthDisabled) => ApiError::new(
            StatusCode::BAD_REQUEST,
            "Authentication Disabled",
            "authentication is disabled on this deployment",
        )
        .into_response(),
        Err(AuthError::InvalidCredentials) => ApiError::new(
            StatusCode::UNAUTHORIZED,
            "Unauthorized",
            "invalid credentials",
        )
        .into_response(),
        Err(err) => {
            tracing::error!(error = %err, "login failed");
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal",
                "login could not be completed",
            )
            .into_response()
        }
    }
}

pub async fn logout(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(token) = cookie_value(&headers, SESSION_COOKIE)
        && let Err(err) = state.auth.logout(&token).await
    {
        tracing::warn!(error = %err, "could not delete session");
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    for cookie in clear_cookies(state.auth.secure_cookies()) {
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
    }
    response
}

pub async fn me(principal: Option<Extension<AuthPrincipal>>) -> Json<MeResponse> {
    let principal = principal
        .map(|Extension(principal)| principal)
        .unwrap_or_else(|| AuthPrincipal::anonymous(false));
    Json(MeResponse {
        authenticated: principal.authenticated,
        user: principal,
    })
}
