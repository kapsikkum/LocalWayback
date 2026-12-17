//! End-to-end auth tests over the mounted axum application.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use localwayback_app::AppState;
use localwayback_auth::{hash_password, revoke_token};
use localwayback_core::config::{Config, DatabaseConfig, ServerConfig};
use localwayback_core::db;
use localwayback_core::repos::users;
use localwayback_server::{ServeSettings, build_app};
use localwayback_storage::StorageRouter;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";

struct Fixture {
    _dir: TempDir,
    state: Arc<AppState>,
    app: Router,
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = db::connect(&DatabaseConfig {
        url: format!("sqlite://{}", dir.path().join("test.db").display()),
        max_connections: 4,
    })
    .await
    .expect("connect");
    db::migrate(&pool).await.expect("migrate");

    let mut config = Config::default();
    config.auth.enabled = true;
    config.server.bind = "127.0.0.1:8420".to_string();
    config.server.base_url = "http://127.0.0.1:8420".to_string();
    config.storage.data_dir = dir.path().join("data");
    config.storage.tiers[0].root = Some(dir.path().join("hot"));

    let router = Arc::new(
        StorageRouter::new(&config.storage, pool.clone(), None)
            .await
            .expect("router"),
    );
    let data_dir = dir.path().join("data");
    let ingest = localwayback_ingest::IngestService::new(
        pool.clone(),
        router.clone(),
        &data_dir,
        config.uploads.clone(),
    )
    .expect("ingest");
    let config = Arc::new(config);
    let state = AppState::new(
        pool,
        router,
        ingest,
        config.clone(),
        data_dir,
        true,
        None,
        None,
    );
    let app = build_app(
        state.clone(),
        &ServeSettings::from_config(&ServerConfig::default()),
    );
    Fixture {
        _dir: dir,
        state,
        app,
    }
}

async fn add_user(state: &AppState, username: &str, role: &str) -> String {
    let hash = hash_password(PASSWORD).expect("hash").into_string();
    users::create(&state.pool, username, Some(&hash), role)
        .await
        .expect("user")
}

async fn request(
    app: &Router,
    method: &str,
    path: &str,
    body: Option<Body>,
    headers: &[(&str, String)],
) -> axum::response::Response {
    let mut builder = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        builder = builder.header(*name, value);
    }
    let body = body.unwrap_or_else(Body::empty);
    app.clone()
        .oneshot(builder.body(body).expect("request"))
        .await
        .expect("response")
}

async fn login(app: &Router, username: &str) -> (StatusCode, Value, String) {
    let body = json!({"username": username, "password": PASSWORD}).to_string();
    let response = request(
        app,
        "POST",
        "/api/v1/auth/login",
        Some(Body::from(body)),
        &[(
            header::CONTENT_TYPE.as_str(),
            "application/json".to_string(),
        )],
    )
    .await;
    let status = response.status();
    let cookie = cookie_header(response.headers());
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("body");
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value, cookie)
}

fn cookie_header(headers: &HeaderMap) -> String {
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| value.split(';').next())
        .collect::<Vec<_>>()
        .join("; ")
}

async fn json_body(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), 256 * 1024)
        .await
        .expect("body");
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

#[tokio::test]
async fn login_ok_wrong_password_and_disabled_user() {
    let fixture = fixture().await;
    add_user(&fixture.state, "alice", "uploader").await;

    let (status, body, cookie) = login(&fixture.app, "alice").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user"]["name"], "alice");
    assert!(cookie.contains("lw_session="), "{cookie}");
    assert!(cookie.contains("lw_csrf="), "{cookie}");

    let wrong = json!({"username": "alice", "password": "wrong horse battery"}).to_string();
    let response = request(
        &fixture.app,
        "POST",
        "/api/v1/auth/login",
        Some(Body::from(wrong)),
        &[(
            header::CONTENT_TYPE.as_str(),
            "application/json".to_string(),
        )],
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    users::set_disabled(&fixture.state.pool, "alice", true)
        .await
        .expect("disable");
    let (status, _, _) = login(&fixture.app, "alice").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn session_expires_and_logout_invalidates() {
    let fixture = fixture().await;
    add_user(&fixture.state, "alice", "uploader").await;

    let (_, _, cookie) = login(&fixture.app, "alice").await;

    let response = request(
        &fixture.app,
        "GET",
        "/api/v1/auth/me",
        None,
        &[(header::COOKIE.as_str(), cookie.clone())],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["authenticated"], true);

    localwayback_core::db::query("UPDATE sessions SET expires_at = 1")
        .execute(&fixture.state.pool)
        .await
        .expect("expire");
    let response = request(
        &fixture.app,
        "GET",
        "/api/v1/auth/me",
        None,
        &[(header::COOKIE.as_str(), cookie.clone())],
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let (_, body, cookie) = login(&fixture.app, "alice").await;
    let csrf = body["csrf_token"].as_str().expect("csrf").to_string();
    let response = request(
        &fixture.app,
        "POST",
        "/api/v1/auth/logout",
        None,
        &[
            (header::COOKIE.as_str(), cookie.clone()),
            ("x-csrf-token", csrf),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    let response = request(
        &fixture.app,
        "GET",
        "/api/v1/auth/me",
        None,
        &[(header::COOKIE.as_str(), cookie)],
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn bearer_tokens_revoke_and_scopes() {
    let fixture = fixture().await;
    let admin = add_user(&fixture.state, "root", "admin").await;

    let read = localwayback_auth::create_token(
        &fixture.state.pool,
        &admin,
        "reader",
        &["read".to_string()],
        None,
    )
    .await
    .expect("token");
    let response = request(
        &fixture.app,
        "GET",
        "/api/v1/auth/me",
        None,
        &[(
            header::AUTHORIZATION.as_str(),
            format!("Bearer {}", read.token),
        )],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    // A read-scoped token may read but not administer.
    let response = request(
        &fixture.app,
        "GET",
        "/api/v1/admin/stats",
        None,
        &[(
            header::AUTHORIZATION.as_str(),
            format!("Bearer {}", read.token),
        )],
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    revoke_token(&fixture.state.pool, &read.id)
        .await
        .expect("revoke");
    let response = request(
        &fixture.app,
        "GET",
        "/api/v1/auth/me",
        None,
        &[(
            header::AUTHORIZATION.as_str(),
            format!("Bearer {}", read.token),
        )],
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let admin_token = localwayback_auth::create_token(
        &fixture.state.pool,
        &admin,
        "admin",
        &["admin".to_string()],
        None,
    )
    .await
    .expect("token");
    let response = request(
        &fixture.app,
        "GET",
        "/api/v1/admin/stats",
        None,
        &[(
            header::AUTHORIZATION.as_str(),
            format!("Bearer {}", admin_token.token),
        )],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn admin_route_requires_admin_role() {
    let fixture = fixture().await;
    add_user(&fixture.state, "curator", "curator").await;
    add_user(&fixture.state, "root", "admin").await;

    let (_, _, curator_cookie) = login(&fixture.app, "curator").await;
    let response = request(
        &fixture.app,
        "GET",
        "/api/v1/admin/stats",
        None,
        &[(header::COOKIE.as_str(), curator_cookie)],
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let (_, _, admin_cookie) = login(&fixture.app, "root").await;
    let response = request(
        &fixture.app,
        "GET",
        "/api/v1/admin/stats",
        None,
        &[(header::COOKIE.as_str(), admin_cookie)],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn csrf_form_post_and_bearer_exemption() {
    let fixture = fixture().await;
    let uploader = add_user(&fixture.state, "alice", "uploader").await;

    let (_, body, cookie) = login(&fixture.app, "alice").await;
    let csrf = body["csrf_token"].as_str().expect("csrf").to_string();

    // Form POST without the double-submit token fails.
    let response = request(
        &fixture.app,
        "POST",
        "/logout",
        Some(Body::from("")),
        &[
            (header::COOKIE.as_str(), cookie.clone()),
            (
                header::CONTENT_TYPE.as_str(),
                "application/x-www-form-urlencoded".to_string(),
            ),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // The same form with the token succeeds.
    let response = request(
        &fixture.app,
        "POST",
        "/logout",
        Some(Body::from(format!("csrf_token={csrf}"))),
        &[
            (header::COOKIE.as_str(), cookie),
            (
                header::CONTENT_TYPE.as_str(),
                "application/x-www-form-urlencoded".to_string(),
            ),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);

    // Bearer requests never need CSRF, even for mutations.
    let write = localwayback_auth::create_token(
        &fixture.state.pool,
        &uploader,
        "writer",
        &["write".to_string()],
        None,
    )
    .await
    .expect("token");
    let response = request(
        &fixture.app,
        "POST",
        "/api/v1/collections",
        Some(Body::from(
            json!({"slug": "csrf-free", "name": "CSRF free"}).to_string(),
        )),
        &[
            (
                header::AUTHORIZATION.as_str(),
                format!("Bearer {}", write.token),
            ),
            (
                header::CONTENT_TYPE.as_str(),
                "application/json".to_string(),
            ),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn password_hashes_stay_out_of_debug_output() {
    let fixture = fixture().await;
    add_user(&fixture.state, "alice", "uploader").await;
    let user = users::get_by_username(&fixture.state.pool, "alice")
        .await
        .expect("query")
        .expect("user");
    let debug = format!("{user:?}");
    assert!(!debug.contains("$argon2"), "{debug}");
    assert!(debug.contains("<redacted>"), "{debug}");
}

async fn form_post(
    app: &Router,
    path: &str,
    cookie: &str,
    csrf: &str,
    fields: &str,
) -> axum::response::Response {
    let body = if fields.is_empty() {
        format!("csrf_token={csrf}")
    } else {
        format!("csrf_token={csrf}&{fields}")
    };
    request(
        app,
        "POST",
        path,
        Some(Body::from(body)),
        &[
            (header::COOKIE.as_str(), cookie.to_string()),
            (
                header::CONTENT_TYPE.as_str(),
                "application/x-www-form-urlencoded".to_string(),
            ),
        ],
    )
    .await
}

async fn response_text(response: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("body");
    String::from_utf8(bytes.to_vec()).expect("utf8")
}

#[tokio::test]
async fn account_page_requires_login_and_renders_header_menu() {
    let fixture = fixture().await;
    add_user(&fixture.state, "alice", "uploader").await;
    add_user(&fixture.state, "root", "admin").await;

    let response = request(&fixture.app, "GET", "/account", None, &[]).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let (_, _, cookie) = login(&fixture.app, "alice").await;
    let response = request(
        &fixture.app,
        "GET",
        "/account",
        None,
        &[(header::COOKIE.as_str(), cookie.clone())],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = response_text(response).await;
    assert!(html.contains("class=\"menu menu-user\""), "{html}");
    assert!(html.contains("name=\"current_password\""), "{html}");
    assert!(html.contains("name=\"scope_read\""), "{html}");
    assert!(html.contains("name=\"scope_write\""), "{html}");
    assert!(!html.contains("Preferences"), "{html}");
    assert!(!html.contains("href=\"/admin\""), "{html}");

    let response = request(
        &fixture.app,
        "GET",
        "/preferences",
        None,
        &[(header::COOKIE.as_str(), cookie)],
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok()),
        Some("/account")
    );

    let (_, _, admin_cookie) = login(&fixture.app, "root").await;
    let response = request(
        &fixture.app,
        "GET",
        "/account",
        None,
        &[(header::COOKIE.as_str(), admin_cookie)],
    )
    .await;
    let admin_html = response_text(response).await;
    assert!(admin_html.contains("href=\"/admin\""), "{admin_html}");
}

#[tokio::test]
async fn account_password_tokens_and_sessions() {
    let fixture = fixture().await;
    add_user(&fixture.state, "alice", "uploader").await;

    let (_, first_body, first_cookie) = login(&fixture.app, "alice").await;
    let first_csrf = first_body["csrf_token"].as_str().expect("csrf").to_string();
    let (_, second_body, second_cookie) = login(&fixture.app, "alice").await;
    let second_csrf = second_body["csrf_token"]
        .as_str()
        .expect("csrf")
        .to_string();
    assert_ne!(first_cookie, second_cookie);

    let response = request(
        &fixture.app,
        "GET",
        "/account",
        None,
        &[(header::COOKIE.as_str(), first_cookie.clone())],
    )
    .await;
    let html = response_text(response).await;
    assert!(html.contains("2 active"), "{html}");
    assert!(html.contains("Log out other sessions"), "{html}");

    let response = form_post(
        &fixture.app,
        "/account/sessions/logout-others",
        &first_cookie,
        &first_csrf,
        "",
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let response = request(
        &fixture.app,
        "GET",
        "/api/v1/auth/me",
        None,
        &[(header::COOKIE.as_str(), second_cookie)],
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = request(
        &fixture.app,
        "GET",
        "/api/v1/auth/me",
        None,
        &[(header::COOKIE.as_str(), first_cookie.clone())],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    // Wrong current password is rejected; the correct one changes the hash.
    let response = form_post(
        &fixture.app,
        "/account/password",
        &first_cookie,
        &first_csrf,
        "current_password=wrong+horse+battery&new_password=new+correct+horse+battery&confirm_password=new+correct+horse+battery",
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        response_text(response)
            .await
            .contains("Current password is incorrect.")
    );
    let response = form_post(
        &fixture.app,
        "/account/password",
        &first_cookie,
        &first_csrf,
        "current_password=correct+horse+battery&new_password=new+correct+horse+battery&confirm_password=new+correct+horse+battery",
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let body = json!({"username": "alice", "password": "new correct horse battery"}).to_string();
    let response = request(
        &fixture.app,
        "POST",
        "/api/v1/auth/login",
        Some(Body::from(body)),
        &[(
            header::CONTENT_TYPE.as_str(),
            "application/json".to_string(),
        )],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    // Minting a token shows the secret once; it works as a bearer token and
    // revoking it from the account page invalidates it.
    let response = form_post(
        &fixture.app,
        "/account/tokens",
        &first_cookie,
        &first_csrf,
        "name=backup&scope_read=1&scope_write=1",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = response_text(response).await;
    let start = html.find("lwb_").expect("raw token is shown once");
    let token: String = html[start..].chars().take(68).collect();
    assert_eq!(token.len(), 68, "{html}");
    let response = request(
        &fixture.app,
        "GET",
        "/api/v1/auth/me",
        None,
        &[(header::AUTHORIZATION.as_str(), format!("Bearer {token}"))],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let token_id: String =
        localwayback_core::db::query_scalar("SELECT id FROM api_tokens WHERE name = ?")
            .bind("backup")
            .fetch_one(&fixture.state.pool)
            .await
            .expect("token row");
    let response = form_post(
        &fixture.app,
        &format!("/account/tokens/{token_id}/delete"),
        &first_cookie,
        &first_csrf,
        "",
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let response = request(
        &fixture.app,
        "GET",
        "/api/v1/auth/me",
        None,
        &[(header::AUTHORIZATION.as_str(), format!("Bearer {token}"))],
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let _ = second_csrf;
}
