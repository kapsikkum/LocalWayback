//! Admin user, token and collection-visibility flows.

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use localwayback_admin::AdminState;
use localwayback_core::config::{Config, DatabaseConfig};
use localwayback_core::db;
use localwayback_core::repos::{audit, collections};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

struct Env {
    _dir: TempDir,
    pool: sqlx::AnyPool,
    state: Arc<AdminState>,
}

async fn env() -> Env {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = Config {
        database: DatabaseConfig {
            url: format!("sqlite://{}", dir.path().join("users.db").display()),
            max_connections: 4,
        },
        ..Config::default()
    };
    let pool = db::connect(&config.database).await.expect("connect");
    db::migrate(&pool).await.expect("migrate");
    db::ensure_instance_meta(&pool).await.expect("meta");
    let state = AdminState::new(pool.clone(), None, None);
    Env {
        _dir: dir,
        pool,
        state,
    }
}

fn app(state: Arc<AdminState>) -> Router {
    localwayback_admin::router(state)
}

async fn request(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    let body = match body {
        Some(value) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let response = app
        .clone()
        .oneshot(builder.body(body).expect("request"))
        .await
        .expect("response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body");
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

async fn create(
    app: &Router,
    username: &str,
    password: &str,
    role: &str,
    quota_bytes: Option<i64>,
) -> (StatusCode, Value) {
    request(
        app,
        "POST",
        "/api/v1/admin/users",
        Some(json!({
            "username": username,
            "password": password,
            "role": role,
            "quota_bytes": quota_bytes,
        })),
    )
    .await
}

const PASSWORD: &str = "correct horse battery";

#[tokio::test]
async fn user_lifecycle_is_real_and_audited() {
    let env = env().await;
    let app = app(env.state.clone());

    let (status, created) = create(&app, "alice", PASSWORD, "uploader", Some(1_073_741_824)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["username"], "alice");
    assert_eq!(created["role"], "uploader");
    assert_eq!(created["quota_bytes"], 1_073_741_824);
    assert_eq!(created["disabled"], false);
    assert_eq!(created["open_sessions"], 0);
    let id = created["id"].as_str().expect("id").to_string();

    let (status, listed) = request(&app, "GET", "/api/v1/admin/users", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["users"][0]["username"], "alice");
    assert_eq!(listed["users"][0]["id"], id);

    let (status, patched) = request(
        &app,
        "PATCH",
        &format!("/api/v1/admin/users/{id}"),
        Some(json!({"role": "viewer", "quota_bytes": null, "disabled": false})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["role"], "viewer");
    assert!(patched["quota_bytes"].is_null());

    let (status, deleted) =
        request(&app, "DELETE", &format!("/api/v1/admin/users/{id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["disabled"], true);

    let (status, listed) = request(&app, "GET", "/api/v1/admin/users", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["users"][0]["disabled"], true);

    let entries = audit::recent(&env.pool, 20).await.expect("audit");
    let actions = entries
        .iter()
        .map(|entry| entry.action.as_str())
        .collect::<Vec<_>>();
    assert!(actions.contains(&"user.create"));
    assert!(actions.contains(&"user.update"));
    assert!(actions.contains(&"user.delete"));
    assert!(entries.iter().all(|entry| entry.actor == "admin"));
}

#[tokio::test]
async fn last_enabled_admin_cannot_be_removed() {
    let env = env().await;
    let app = app(env.state.clone());

    let (status, first) = create(&app, "root-one", PASSWORD, "admin", None).await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let first_id = first["id"].as_str().expect("id").to_string();

    let (status, body) = request(
        &app,
        "PATCH",
        &format!("/api/v1/admin/users/{first_id}"),
        Some(json!({"role": "viewer"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("last enabled admin")
    );

    let (status, body) = request(
        &app,
        "PATCH",
        &format!("/api/v1/admin/users/{first_id}"),
        Some(json!({"disabled": true})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    let (status, body) = request(
        &app,
        "DELETE",
        &format!("/api/v1/admin/users/{first_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    let (status, second) = create(&app, "root-two", PASSWORD, "admin", None).await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    let second_id = second["id"].as_str().expect("id").to_string();

    let (status, demoted) = request(
        &app,
        "PATCH",
        &format!("/api/v1/admin/users/{first_id}"),
        Some(json!({"role": "curator"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{demoted}");
    assert_eq!(demoted["role"], "curator");

    let (status, body) = request(
        &app,
        "PATCH",
        &format!("/api/v1/admin/users/{second_id}"),
        Some(json!({"disabled": true})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
}

#[tokio::test]
async fn force_logout_and_disable_revoke_sessions() {
    let env = env().await;
    let app = app(env.state.clone());
    let (status, created) = create(&app, "session-user", PASSWORD, "viewer", None).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().expect("id").to_string();
    let now = localwayback_core::ids::now_ms();
    for index in 0..2 {
        localwayback_core::db::query(
            "INSERT INTO sessions
                (id, user_id, token_hash, csrf, user_agent, ip, expires_at, created_at, last_seen_at)
             VALUES (?, ?, ?, ?, NULL, NULL, ?, ?, ?)",
        )
        .bind(format!("session-{index}"))
        .bind(&id)
        .bind(format!("hash-{index}"))
        .bind(format!("csrf-{index}"))
        .bind(now + 3_600_000)
        .bind(now)
        .bind(now)
        .execute(&env.pool)
        .await
        .expect("session");
    }

    let (status, body) = request(
        &app,
        "POST",
        &format!("/api/v1/admin/users/{id}/logout"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let remaining: i64 =
        localwayback_core::db::query_scalar("SELECT COUNT(*) FROM sessions WHERE user_id = ?")
            .bind(&id)
            .fetch_one(&env.pool)
            .await
            .expect("count");
    assert_eq!(remaining, 0);

    localwayback_core::db::query(
        "INSERT INTO sessions
            (id, user_id, token_hash, csrf, user_agent, ip, expires_at, created_at, last_seen_at)
         VALUES ('session-again', ?, 'hash-again', 'csrf-again', NULL, NULL, ?, ?, ?)",
    )
    .bind(&id)
    .bind(now + 3_600_000)
    .bind(now)
    .bind(now)
    .execute(&env.pool)
    .await
    .expect("session");
    let (status, body) = request(
        &app,
        "PATCH",
        &format!("/api/v1/admin/users/{id}"),
        Some(json!({"disabled": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let remaining: i64 =
        localwayback_core::db::query_scalar("SELECT COUNT(*) FROM sessions WHERE user_id = ?")
            .bind(&id)
            .fetch_one(&env.pool)
            .await
            .expect("count");
    assert_eq!(remaining, 0);
}

#[tokio::test]
async fn duplicates_weak_passwords_and_unknown_roles_are_rejected() {
    let env = env().await;
    let app = app(env.state.clone());

    let (status, _) = create(&app, "reader", PASSWORD, "viewer", None).await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, body) = create(&app, "reader", PASSWORD, "viewer", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("already exists")
    );

    let (status, body) = create(&app, "weak", "short", "viewer", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("at least")
    );

    let (status, body) = create(&app, "owner", PASSWORD, "owner", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("unknown UserRole")
    );

    let (status, body) = create(&app, "two words", PASSWORD, "viewer", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("whitespace")
    );
}

#[tokio::test]
async fn token_is_shown_once_listed_without_secret_and_revoked() {
    let env = env().await;
    let app = app(env.state.clone());

    let (status, created) = create(&app, "backup", PASSWORD, "uploader", None).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().expect("id").to_string();

    let (status, minted) = request(
        &app,
        "POST",
        &format!("/api/v1/admin/users/{id}/tokens"),
        Some(json!({
            "name": "nightly",
            "scopes": ["read", "write"],
            "expires_in_days": 30,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{minted}");
    let raw = minted["token"].as_str().expect("raw token");
    assert!(raw.starts_with("lwb_"));
    assert_eq!(minted["name"], "nightly");
    let token_id = minted["id"].as_str().expect("token id").to_string();

    let (status, listed) = request(
        &app,
        "GET",
        &format!("/api/v1/admin/users/{id}/tokens"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["tokens"][0]["id"], token_id);
    assert!(listed["tokens"][0]["token"].is_null());
    assert_eq!(listed["tokens"][0]["scopes"][0], "read");

    let (status, revoked) = request(
        &app,
        "DELETE",
        &format!("/api/v1/admin/users/{id}/tokens/{token_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{revoked}");
    assert_eq!(revoked["revoked"], true);

    let (status, listed) = request(
        &app,
        "GET",
        &format!("/api/v1/admin/users/{id}/tokens"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(listed["tokens"].as_array().expect("array").is_empty());

    let entries = audit::recent(&env.pool, 20).await.expect("audit");
    let actions = entries
        .iter()
        .map(|entry| entry.action.as_str())
        .collect::<Vec<_>>();
    assert!(actions.contains(&"user.token.create"));
    assert!(actions.contains(&"user.token.revoke"));
    assert!(!entries.iter().any(|entry| {
        entry
            .detail_json
            .as_deref()
            .unwrap_or_default()
            .contains(raw)
    }));
}

#[tokio::test]
async fn collection_visibility_persists_and_is_validated() {
    let env = env().await;
    let app = app(env.state.clone());
    collections::create(&env.pool, "photos", "Photos", None, None, "public")
        .await
        .expect("collection");

    let (status, listed) = request(&app, "GET", "/api/v1/admin/collections/visibility", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["collections"][0]["slug"], "photos");
    assert_eq!(listed["collections"][0]["visibility"], "public");

    let (status, changed) = request(
        &app,
        "PATCH",
        "/api/v1/admin/collections/photos/visibility",
        Some(json!({"visibility": "private"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["visibility"], "private");

    let record = collections::get_by_slug(&env.pool, "photos")
        .await
        .expect("read")
        .expect("collection");
    assert_eq!(record.visibility, "private");

    let (status, body) = request(
        &app,
        "PATCH",
        "/api/v1/admin/collections/photos/visibility",
        Some(json!({"visibility": "secret"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}
