//! Saved searches and token-gated feeds (§11).
//!
//! These tests exercise the real axum app with auth enabled: per-user
//! ownership, digest-only feed tokens, feed revocation and feed visibility.

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use localwayback_app::AppState;
use localwayback_auth::create_token;
use localwayback_core::config::{Config, DatabaseConfig, ServerConfig};
use localwayback_core::db;
use localwayback_core::repos::items::{self, NewItem};
use localwayback_core::repos::{saved_searches, users};
use localwayback_server::{ServeSettings, build_app};
use localwayback_storage::StorageRouter;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tower::ServiceExt;

struct Fixture {
    _dir: TempDir,
    state: Arc<AppState>,
    app: Router,
}

async fn fixture(auth_enabled: bool, public_read: bool) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = db::connect(&DatabaseConfig {
        url: format!("sqlite://{}", dir.path().join("test.db").display()),
        max_connections: 4,
    })
    .await
    .expect("connect");
    db::migrate(&pool).await.expect("migrate");

    let mut config = Config::default();
    config.auth.enabled = auth_enabled;
    config.server.public_read = public_read;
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
        auth_enabled,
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

async fn user(state: &AppState, name: &str, role: &str) -> (String, String) {
    let id = users::create(&state.pool, name, None, role)
        .await
        .expect("user");
    let token = create_token(
        &state.pool,
        &id,
        "test",
        &["read".to_string(), "write".to_string()],
        None,
    )
    .await
    .expect("token");
    (id, token.token)
}

async fn send(
    app: &Router,
    method: &str,
    path: &str,
    body: Option<String>,
    headers: &[(&str, String)],
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        builder = builder.header(*name, value);
    }
    let response = app
        .clone()
        .oneshot(
            builder
                .body(body.map_or_else(Body::empty, Body::from))
                .expect("request"),
        )
        .await
        .expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), 2 * 1024 * 1024)
        .await
        .expect("body")
        .to_vec();
    (status, headers, body)
}

fn bearer(token: &str) -> Vec<(&'static str, String)> {
    vec![(header::AUTHORIZATION.as_str(), format!("Bearer {token}"))]
}

fn json_headers() -> Vec<(&'static str, String)> {
    vec![(
        header::CONTENT_TYPE.as_str(),
        "application/json".to_string(),
    )]
}

fn value(body: &[u8]) -> Value {
    serde_json::from_slice(body)
        .unwrap_or_else(|err| panic!("json: {err} body={}", String::from_utf8_lossy(body)))
}

async fn create_search(app: &Router, token: &str, name: &str, query: &str) -> (StatusCode, Value) {
    let body = json!({"name": name, "query": query}).to_string();
    let mut headers = bearer(token);
    headers.extend(json_headers());
    let (status, _, body) = send(app, "POST", "/api/v1/saved-searches", Some(body), &headers).await;
    (status, value(&body))
}

async fn seed_item(
    pool: &sqlx::AnyPool,
    title: &str,
    visibility: &str,
    embargo_until: Option<i64>,
) -> String {
    let mut item = NewItem::new(title, "manual", "manual");
    item.visibility = visibility.to_string();
    let id = items::insert(pool, &item).await.expect("item");
    if let Some(until) = embargo_until {
        localwayback_core::db::query("UPDATE items SET embargo_until = ? WHERE id = ?")
            .bind(until)
            .bind(&id)
            .execute(pool)
            .await
            .expect("embargo");
    }
    id
}

#[tokio::test]
async fn saved_searches_are_private_to_their_owner() {
    let fixture = fixture(true, true).await;
    let app = &fixture.app;
    let (_, alice) = user(&fixture.state, "alice", "viewer").await;
    let (_, bob) = user(&fixture.state, "bob", "viewer").await;
    let (_, admin) = user(&fixture.state, "root", "admin").await;

    let (status, created) = create_search(app, &alice, "Alice photos", "photos").await;
    assert_eq!(status, StatusCode::CREATED, "{}", created);
    let id = created["id"].as_str().expect("id").to_string();
    assert_eq!(created["name"], "Alice photos");
    assert!(created.get("feed_token_hash").is_none(), "{created}");

    let (status, _, body) = send(app, "GET", "/api/v1/saved-searches", None, &bearer(&alice)).await;
    assert_eq!(status, StatusCode::OK);
    let rows = value(&body);
    assert_eq!(rows.as_array().expect("array").len(), 1);

    let (status, _, body) = send(app, "GET", "/api/v1/saved-searches", None, &bearer(&bob)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value(&body).as_array().expect("array").len(), 0);

    // Bob cannot patch or delete Alice's row, and learns nothing about it.
    let patch = json!({"name": "stolen"}).to_string();
    let mut headers = bearer(&bob);
    headers.extend(json_headers());
    let (status, _, _) = send(
        app,
        "PATCH",
        &format!("/api/v1/saved-searches/{id}"),
        Some(patch),
        &headers,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = send(
        app,
        "DELETE",
        &format!("/api/v1/saved-searches/{id}"),
        None,
        &bearer(&bob),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Administrators may see all rows.
    let (status, _, body) = send(app, "GET", "/api/v1/saved-searches", None, &bearer(&admin)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value(&body).as_array().expect("array").len(), 1);

    // Anonymous callers cannot list or create.
    let (status, _, _) = send(app, "GET", "/api/v1/saved-searches", None, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let body = json!({"name": "anon", "query": "x"}).to_string();
    let (status, _, _) = send(
        app,
        "POST",
        "/api/v1/saved-searches",
        Some(body),
        &json_headers(),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn feed_tokens_are_hashed_and_revocable() {
    let fixture = fixture(true, true).await;
    let app = &fixture.app;
    let (_, alice) = user(&fixture.state, "alice", "viewer").await;
    let (_, bob) = user(&fixture.state, "bob", "viewer").await;
    let (_, created) = create_search(app, &alice, "Needles", "needle").await;
    let id = created["id"].as_str().expect("id").to_string();

    // Another user cannot mint a token for Alice's search.
    let (status, _, _) = send(
        app,
        "POST",
        &format!("/api/v1/saved-searches/{id}/feed-token"),
        None,
        &bearer(&bob),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, headers, body) = send(
        app,
        "POST",
        &format!("/api/v1/saved-searches/{id}/feed-token"),
        None,
        &bearer(&alice),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let token = value(&body)["token"].as_str().expect("token").to_string();
    let rss_url = value(&body)["rss_url"]
        .as_str()
        .expect("rss url")
        .to_string();
    assert!(rss_url.ends_with(&format!("/feeds/search/{token}.xml")));

    // The database keeps only the digest.
    let hash: Option<String> = localwayback_core::db::query_scalar(
        "SELECT feed_token_hash FROM saved_searches WHERE id = ?",
    )
    .bind(&id)
    .fetch_one(&fixture.state.pool)
    .await
    .expect("hash");
    let hash = hash.expect("hash present");
    assert_ne!(hash, token);
    let secret = token.split_once('_').expect("id_secret").1;
    let digest = Sha256::digest(secret.as_bytes());
    assert_eq!(hash, hex::encode(digest));

    // No session and no Authorization header: the token is the whole credential.
    let (status, headers, body) =
        send(app, "GET", &format!("/feeds/search/{token}.xml"), None, &[]).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/rss+xml; charset=utf-8")
    );
    assert!(String::from_utf8_lossy(&body).contains("<rss version=\"2.0\""));

    // A wrong secret, and a valid token after revocation, both 404.
    let mut wrong = token.clone();
    let last = wrong.pop().expect("non-empty");
    wrong.push(if last == '0' { '1' } else { '0' });
    let (status, _, _) = send(app, "GET", &format!("/feeds/search/{wrong}.xml"), None, &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = send(
        app,
        "GET",
        &format!("/feeds/search/{token}.atom"),
        None,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, _) = send(
        app,
        "DELETE",
        &format!("/api/v1/saved-searches/{id}/feed-token"),
        None,
        &bearer(&alice),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = send(app, "GET", &format!("/feeds/search/{token}.xml"), None, &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn feeds_escape_xml_and_hide_private_items() {
    let fixture = fixture(true, true).await;
    let app = &fixture.app;
    let (_, alice) = user(&fixture.state, "alice", "viewer").await;

    let public = seed_item(
        &fixture.state.pool,
        "needle A & B <script>alert(\"x\")</script>",
        "public",
        None,
    )
    .await;
    let private = seed_item(&fixture.state.pool, "needle private", "private", None).await;
    let embargoed = seed_item(
        &fixture.state.pool,
        "needle embargoed",
        "public",
        Some(localwayback_core::ids::now_ms() + 86_400_000),
    )
    .await;

    let (_, created) = create_search(app, &alice, "Needles", "needle").await;
    let id = created["id"].as_str().expect("id").to_string();
    let (_, _, body) = send(
        app,
        "POST",
        &format!("/api/v1/saved-searches/{id}/feed-token"),
        None,
        &bearer(&alice),
    )
    .await;
    let token = value(&body)["token"].as_str().expect("token").to_string();

    let (status, headers, body) =
        send(app, "GET", &format!("/feeds/search/{token}.xml"), None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/rss+xml; charset=utf-8")
    );
    let xml = String::from_utf8(body).expect("utf8");
    assert!(xml.contains("A &amp; B &lt;script&gt;"), "{xml}");
    assert!(!xml.contains("<script>"), "{xml}");
    assert!(xml.contains(&format!("/items/{public}")), "{xml}");
    assert!(!xml.contains(&private), "private item leaked: {xml}");
    assert!(!xml.contains(&embargoed), "embargoed item leaked: {xml}");
    assert!(xml.contains("<pubDate>"), "{xml}");
    assert!(xml.contains(" GMT</pubDate>"), "{xml}");

    let (status, headers, body) = send(
        app,
        "GET",
        &format!("/feeds/search/{token}.atom"),
        None,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/atom+xml; charset=utf-8")
    );
    let atom = String::from_utf8(body).expect("utf8");
    assert!(atom.starts_with("<?xml version=\"1.0\" encoding=\"utf-8\"?>"));
    assert!(atom.contains("<feed xmlns=\"http://www.w3.org/2005/Atom\">"));
    assert!(atom.contains("<entry>"));
    assert!(atom.contains("<id>"));
    assert!(atom.contains("<updated>"));
    assert!(atom.contains(&format!("/items/{public}")));
    assert!(!atom.contains(&private), "private item leaked: {atom}");
    assert!(!atom.contains(&embargoed), "embargoed item leaked: {atom}");
    // RFC 3339 timestamps end with Z and carry a T separator.
    assert!(atom.contains("T") && atom.contains("Z</updated>"), "{atom}");
}

#[tokio::test]
async fn search_page_offers_save_form_and_autodiscovery() {
    let fixture = fixture(false, true).await;
    let app = &fixture.app;
    seed_item(&fixture.state.pool, "needle in a haystack", "public", None).await;

    // Auth disabled: the single operator can save, with a NULL user_id.
    let (status, _, body) = send(
        app,
        "POST",
        "/search/saved",
        Some("name=Needles&q=needle".to_string()),
        &[(
            header::CONTENT_TYPE.as_str(),
            "application/x-www-form-urlencoded".to_string(),
        )],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::SEE_OTHER,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let rows = saved_searches::list(&fixture.state.pool, None, true)
        .await
        .expect("list");
    assert_eq!(rows.len(), 1);
    let row = &rows[0];

    let (status, _, body) = send(app, "GET", "/search?q=needle", None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("utf8");
    assert!(html.contains("Save this search"), "{html}");
    assert!(html.contains("Needles"), "{html}");
    assert!(html.contains("in a haystack"), "{html}");

    let token = saved_searches::mint_feed_token(&fixture.state.pool, &row.id)
        .await
        .expect("token");
    let (status, _, body) = send(
        app,
        "GET",
        &format!("/search?saved={}&feed={token}", row.id),
        None,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("utf8");
    assert!(
        html.contains("<link rel=\"alternate\" type=\"application/rss+xml\""),
        "{html}"
    );
    assert!(
        html.contains(&format!("/feeds/search/{token}.xml")),
        "{html}"
    );

    // Minting through the UI shows the raw URL exactly once, marked no-store.
    let (status, headers, body) = send(
        app,
        "POST",
        &format!("/search/saved/{}/feed", row.id),
        None,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let html = String::from_utf8(body).expect("utf8");
    assert!(html.contains("/feeds/search/"), "{html}");
    assert!(html.contains(".xml"), "{html}");
    assert!(html.contains(".atom"), "{html}");
}

#[tokio::test]
async fn anonymous_search_page_shows_a_login_hint() {
    let fixture = fixture(true, true).await;
    let (status, _, body) = send(&fixture.app, "GET", "/search?q=needle", None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("utf8");
    assert!(html.contains("Log in to save searches"), "{html}");
    assert!(!html.contains("Save this search"), "{html}");
}
