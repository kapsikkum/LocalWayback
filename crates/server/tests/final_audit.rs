//! Item ownership, quota on direct uploads, access to /oai, /metrics and the
//! OpenAPI list, and cache headers for signed-in JSON.

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use localwayback_app::AppState;
use localwayback_auth::{create_token, hash_password};
use localwayback_core::config::{Config, DatabaseConfig, ServerConfig};
use localwayback_core::db;
use localwayback_core::repos::{items, users};
use localwayback_ingest::{IngestRequest, IngestService};
use localwayback_server::{ServeSettings, build_app};
use localwayback_storage::StorageRouter;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";
const BOUNDARY: &str = "XFINALAUDITX";

struct Fixture {
    _dir: TempDir,
    state: Arc<AppState>,
    app: Router,
}

async fn fixture(public_read: bool) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = db::connect(&DatabaseConfig {
        url: format!("sqlite://{}", dir.path().join("final.db").display()),
        max_connections: 4,
    })
    .await
    .expect("connect");
    db::migrate(&pool).await.expect("migrate");

    let mut config = Config::default();
    config.auth.enabled = true;
    config.server.public_read = public_read;
    config.server.base_url = "http://archive.test".to_string();
    config.storage.data_dir = dir.path().join("data");
    config.storage.tiers[0].root = Some(dir.path().join("hot"));
    let router = Arc::new(
        StorageRouter::new(&config.storage, pool.clone(), None)
            .await
            .expect("router"),
    );
    let data_dir = dir.path().join("data");
    let ingest = IngestService::new(
        pool.clone(),
        router.clone(),
        &data_dir,
        config.uploads.clone(),
    )
    .expect("ingest");
    let state = AppState::new(
        pool,
        router,
        ingest,
        Arc::new(config),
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

/// Create a user and return `(user id, bearer token)`.
async fn user_with_token(
    state: &AppState,
    name: &str,
    role: &str,
    scope: &str,
) -> (String, String) {
    let hash = hash_password(PASSWORD).expect("hash").into_string();
    let id = users::create(&state.pool, name, Some(&hash), role)
        .await
        .expect("user");
    let token = create_token(&state.pool, &id, name, &[scope.to_string()], None)
        .await
        .expect("token");
    (id, token.token)
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    content_type: Option<&str>,
    body: Body,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(content_type) = content_type {
        builder = builder.header(header::CONTENT_TYPE, content_type);
    }
    let response = app
        .clone()
        .oneshot(builder.body(body).expect("request"))
        .await
        .expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body");
    (status, headers, bytes.to_vec())
}

async fn json_call(
    app: &Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    payload: Value,
) -> (StatusCode, Value) {
    let (status, _, bytes) = call(
        app,
        method,
        uri,
        token,
        Some("application/json"),
        Body::from(payload.to_string()),
    )
    .await;
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn direct_upload(
    app: &Router,
    token: &str,
    filename: &str,
    content: &str,
) -> (StatusCode, Value) {
    let body = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n\
         Content-Type: text/plain\r\n\r\n{content}\r\n--{BOUNDARY}--\r\n"
    );
    let (status, _, bytes) = call(
        app,
        "POST",
        "/api/v1/items",
        Some(token),
        Some(&format!("multipart/form-data; boundary={BOUNDARY}")),
        Body::from(body),
    )
    .await;
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn uploader_edits_only_their_own_items() {
    let fixture = fixture(true).await;
    let (up1_id, up1) = user_with_token(&fixture.state, "up1", "uploader", "write").await;
    let (_, up2) = user_with_token(&fixture.state, "up2", "uploader", "write").await;
    let (_, curator) = user_with_token(&fixture.state, "cur", "curator", "write").await;

    let (status, created) = direct_upload(&fixture.app, &up1, "mine.txt", "hello owner").await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let item = created["item_id"].as_str().expect("item id").to_string();
    assert_eq!(
        items::created_by(&fixture.state.pool, &item)
            .await
            .expect("owner"),
        Some(up1_id.clone()),
        "direct upload is bound to the principal"
    );

    let uri = format!("/api/v1/items/{item}");
    let (status, _) = json_call(
        &fixture.app,
        "PATCH",
        &uri,
        Some(&up2),
        json!({"title": "x"}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "another uploader cannot edit"
    );
    let (status, _, _) = call(
        &fixture.app,
        "DELETE",
        &uri,
        Some(&up2),
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "another uploader cannot delete"
    );

    let (status, body) = json_call(
        &fixture.app,
        "PATCH",
        &uri,
        Some(&up1),
        json!({"title": "renamed"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["title"], "renamed");

    let (status, _, _) = call(
        &fixture.app,
        "POST",
        &format!("{uri}/pin"),
        Some(&up1),
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "pinning stays a curator action"
    );

    let (status, _) = json_call(
        &fixture.app,
        "PATCH",
        &uri,
        Some(&curator),
        json!({"title": "curated"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "a curator edits any item");

    let (status, _, _) = call(
        &fixture.app,
        "DELETE",
        &uri,
        Some(&up1),
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "the owner may delete");
    let (status, _, _) = call(&fixture.app, "GET", &uri, Some(&up1), None, Body::empty()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // An item with no recorded owner (CLI, importer) is curator-only.
    let orphan = fixture
        .state
        .ingest
        .ingest_stream(
            Box::pin(std::io::Cursor::new(b"imported".to_vec())),
            IngestRequest {
                size_hint: Some(8),
                ..IngestRequest::new("imported.txt")
            },
        )
        .await
        .expect("ingest")
        .item_id;
    let uri = format!("/api/v1/items/{orphan}");
    let (status, _) = json_call(
        &fixture.app,
        "PATCH",
        &uri,
        Some(&up1),
        json!({"title": "x"}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = json_call(
        &fixture.app,
        "PATCH",
        &uri,
        Some(&curator),
        json!({"title": "ok"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn direct_upload_is_bound_to_the_user_quota() {
    let fixture = fixture(true).await;
    let (user_id, token) = user_with_token(&fixture.state, "small", "uploader", "write").await;
    localwayback_core::db::query("UPDATE users SET quota_bytes = 12 WHERE id = ?")
        .bind(&user_id)
        .execute(&fixture.state.pool)
        .await
        .expect("quota");

    let (status, body) = direct_upload(&fixture.app, &token, "a.txt", "0123456789").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let used = users::get(&fixture.state.pool, &user_id)
        .await
        .expect("user")
        .expect("row")
        .used_bytes;
    assert_eq!(used, 10, "direct upload counts against the user");

    let (status, body) = direct_upload(&fixture.app, &token, "b.txt", "0123456789").await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    let used = users::get(&fixture.state.pool, &user_id)
        .await
        .expect("user")
        .expect("row")
        .used_bytes;
    assert_eq!(used, 10, "a refused upload is not counted");
}

#[tokio::test]
async fn oai_metrics_and_openapi_follow_access_rules() {
    let fixture = fixture(false).await;
    let (_, reader) = user_with_token(&fixture.state, "reader", "viewer", "read").await;
    let (_, admin) = user_with_token(&fixture.state, "root", "admin", "admin").await;

    for uri in ["/oai?verb=Identify", "/api/v1/openapi.json", "/metrics"] {
        let (status, _, _) = call(&fixture.app, "GET", uri, None, None, Body::empty()).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{uri} needs sign-in when public_read = false"
        );
    }
    let (status, _, body) = call(
        &fixture.app,
        "GET",
        "/oai?verb=Identify",
        Some(&reader),
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "body={}",
        String::from_utf8_lossy(&body)
    );
    assert!(String::from_utf8_lossy(&body).contains("<Identify>"));

    let (status, _, _) = call(
        &fixture.app,
        "GET",
        "/metrics",
        Some(&reader),
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "metrics need an admin");
    let (status, _, _) = call(
        &fixture.app,
        "GET",
        "/metrics",
        Some(&admin),
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, headers, body) = call(
        &fixture.app,
        "GET",
        "/api/v1/openapi.json",
        Some(&reader),
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    let doc: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(doc["openapi"], "3.1.0");
    assert!(doc["paths"]["/api/v1/items/{id}"]["patch"].is_object());
    assert!(doc["paths"]["/oai"]["get"].is_object());
    assert!(doc.get("components").is_none(), "no invented schemas");
}

#[tokio::test]
async fn signed_in_json_and_html_are_never_stored_by_caches() {
    let fixture = fixture(true).await;
    let (_, token) = user_with_token(&fixture.state, "viewer", "viewer", "read").await;
    let (_, admin) = user_with_token(&fixture.state, "root", "admin", "admin").await;

    let (status, headers, _) = call(
        &fixture.app,
        "GET",
        "/api/v1/items",
        Some(&token),
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );

    let (target_id, _) = user_with_token(&fixture.state, "target", "uploader", "read").await;
    let (status, headers, _) = call(
        &fixture.app,
        "POST",
        &format!("/api/v1/admin/users/{target_id}/tokens"),
        Some(&admin),
        Some("application/json"),
        Body::from(json!({"name": "probe", "scopes": ["read"]}).to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store"),
        "the response carrying a raw token must not be cacheable"
    );
}
