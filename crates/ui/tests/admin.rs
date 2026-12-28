//! Admin console tests: real data, real mutations, honest placeholders, CSP.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use localwayback_app::AppState;
use localwayback_core::config::{Config, DatabaseConfig};
use localwayback_core::db;
use localwayback_core::jobs::JobQueue;
use localwayback_core::repos::blobs::{self, NewBlob};
use localwayback_core::repos::items::{self, NewItem};
use localwayback_core::repos::{collections, replicas};
use localwayback_ingest::IngestService;
use localwayback_storage::StorageRouter;
use localwayback_ui::account::router as account_router;
use localwayback_ui::admin::{router, static_router};
use sha2::Digest;
use tempfile::TempDir;
use tower::ServiceExt;

const ROUTES: &[&str] = &[
    "/admin",
    "/admin/users",
    "/admin/audit",
    "/admin/backups",
    "/admin/config",
    "/admin/logs",
    "/admin/integrity",
    "/admin/integrity/blobs",
    "/admin/integrity/blobs/latest",
    "/admin/integrity/at-risk",
    "/admin/integrity/notifications",
    "/admin/crawl",
    "/admin/takedowns",
    "/admin/jobs",
];

const CORE_HREFS: &[&str] = &[
    "/",
    "/web",
    "/web/",
    "/git",
    "/git/",
    "/torrents",
    "/ingest",
    "/search",
    "/static/design-system.css",
    "/static/shard.css",
    "/account",
];

struct Env {
    _dir: TempDir,
    state: Arc<AppState>,
    queue: Arc<JobQueue>,
}

async fn env() -> Env {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config {
        database: DatabaseConfig {
            url: format!("sqlite://{}", dir.path().join("ui.db").display()),
            max_connections: 4,
        },
        ..Config::default()
    };
    config.storage.data_dir = dir.path().join("data");
    config.storage.tiers[0].root = Some(dir.path().join("hot"));
    config.validate().expect("config");
    std::fs::create_dir_all(&config.storage.data_dir).expect("data dir");

    let pool = db::connect(&config.database).await.expect("connect");
    db::migrate(&pool).await.expect("migrate");
    db::ensure_instance_meta(&pool).await.expect("meta");
    let queue = Arc::new(JobQueue::new(
        pool.clone(),
        "ui-test",
        Duration::from_secs(60),
    ));
    let router = Arc::new(
        StorageRouter::new(&config.storage, pool.clone(), Some(queue.clone()))
            .await
            .expect("router"),
    );
    let data_dir = config.storage.data_dir.clone();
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
        false,
        Some(queue.clone()),
        None,
    );
    Env {
        _dir: dir,
        state,
        queue,
    }
}

fn app(state: Arc<AppState>) -> Router {
    router(state).merge(static_router())
}

async fn get_with(app: &Router, uri: &str, headers: HeaderMap) -> (StatusCode, String, HeaderMap) {
    let mut builder = Request::builder().uri(uri);
    for (name, value) in headers.iter() {
        builder = builder.header(name, value);
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::empty()).expect("request"))
        .await
        .expect("router responds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body reads");
    (
        status,
        String::from_utf8(bytes.to_vec()).expect("utf-8"),
        headers,
    )
}

async fn get(app: &Router, uri: &str) -> (StatusCode, String, HeaderMap) {
    get_with(app, uri, HeaderMap::new()).await
}

async fn post_form(app: &Router, uri: &str, body: &str) -> (StatusCode, HeaderMap) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body.to_string()))
                .expect("request"),
        )
        .await
        .expect("router responds");
    (response.status(), response.headers().clone())
}

async fn post_form_body(app: &Router, uri: &str, body: &str) -> (StatusCode, String) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body.to_string()))
                .expect("request"),
        )
        .await
        .expect("router responds");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body reads");
    (status, String::from_utf8(bytes.to_vec()).expect("utf-8"))
}

async fn seed_item(env: &Env, data: &[u8], title: &str) -> String {
    let hash = blake3::hash(data).to_hex().to_string();
    let sha256 = hex::encode(sha2::Sha256::digest(data));
    let now = localwayback_core::ids::now_ms();
    blobs::upsert(
        &env.state.pool,
        &NewBlob {
            blake3_hex: hash.clone(),
            sha256_hex: sha256,
            size_bytes: data.len() as u64,
            mime: Some("text/plain".to_string()),
            media_kind: "text".to_string(),
            format_id: None,
        },
        now,
    )
    .await
    .expect("blob");
    replicas::upsert_present(
        &env.state.pool,
        &hash,
        "hot",
        &format!("blobs/test/{hash}"),
        data.len() as u64,
        now,
    )
    .await
    .expect("replica");
    let item = NewItem {
        primary_blob_hash: Some(hash.clone()),
        size_bytes: Some(data.len() as i64),
        media_kind: Some("text".to_string()),
        mime: Some("text/plain".to_string()),
        ..NewItem::new(title, "upload", "upload")
    };
    items::insert(&env.state.pool, &item).await.expect("item");
    hash
}

#[tokio::test]
async fn every_admin_route_renders_with_chrome() {
    let env = env().await;
    seed_item(&env, b"seed", "Seed item").await;
    let app = app(env.state.clone());
    for route in ROUTES {
        let (status, body, headers) = get(&app, route).await;
        assert_eq!(status, StatusCode::OK, "{route} should be 200");
        assert!(body.len() > 1_000, "{route} has real content");
        assert!(body.contains("<!doctype html>"), "{route} is a document");
        assert!(
            body.contains("data-theme=\""),
            "{route} renders the resolved theme server-side"
        );
        assert!(
            body.contains("Skip to content"),
            "{route} keeps the skip link"
        );
        assert!(body.contains("LocalWayback"), "{route} keeps the header");
        assert!(
            body.contains("class=\"foot-site\""),
            "{route} keeps the footer"
        );
        assert!(body.contains("</html>"), "{route} closes the document");

        let csp = headers
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|value| value.to_str().ok())
            .expect("CSP header present");
        assert!(
            csp.contains("script-src 'self'"),
            "no inline script allowed"
        );
        assert!(csp.contains("style-src 'self'"), "no inline style allowed");
    }
}

#[tokio::test]
async fn no_inline_script_or_style_anywhere() {
    let env = env().await;
    seed_item(&env, b"seed", "Seed item").await;
    let app = app(env.state.clone());
    for route in ROUTES {
        let (_, body, _) = get(&app, route).await;
        assert!(
            !body.contains("style="),
            "{route} must not use a style attribute"
        );
        assert!(
            !body.contains("<script>"),
            "{route} must not contain an inline script"
        );
        assert!(
            body.contains("<script src=\"/static/theme.js"),
            "{route} boots the theme from the external script"
        );
    }
}

#[tokio::test]
async fn admin_subnav_is_grouped_and_dropped_duplicates() {
    let env = env().await;
    let app = app(env.state.clone());
    let (status, body, _) = get(&app, "/admin").await;
    assert_eq!(status, StatusCode::OK);
    let subnav = body
        .split("<nav class=\"subnav\"")
        .nth(1)
        .and_then(|rest| rest.split("</nav>").next())
        .expect("admin subnav");
    for group in ["Monitor", "Sources", "Operations"] {
        assert!(
            subnav.contains(&format!(">{group}</div>")),
            "missing group {group}"
        );
    }
    for href in [
        "/admin",
        "/admin/integrity",
        "/admin/jobs",
        "/admin/logs",
        "/admin/crawl",
        "/torrents",
        "/admin/users",
        "/admin/takedowns",
        "/admin/backups",
        "/admin/audit",
        "/admin/config",
    ] {
        assert!(
            subnav.contains(&format!("href=\"{href}\"")),
            "subnav missing {href}"
        );
    }
    assert!(
        !subnav.contains("href=\"/preferences\""),
        "Preferences left the subnav"
    );
    assert!(
        !subnav.contains("href=\"/admin/blobs\""),
        "Blobs moved under Integrity"
    );
    assert!(
        !subnav.contains("href=\"/admin/at-risk\""),
        "At-risk moved under Integrity"
    );
    assert!(
        !subnav.contains("href=\"/admin/notifications\""),
        "Notifications moved under Integrity"
    );
    assert!(
        !subnav.contains("href=\"/admin/torrents\""),
        "Torrents moved to /torrents"
    );
}

#[tokio::test]
async fn audit_rows_are_escaped() {
    let env = env().await;
    localwayback_core::repos::audit::append(
        &env.state.pool,
        "tester",
        "item.origin.corrected",
        Some("item"),
        Some("01ABC"),
        Some("<script>alert('review')</script>"),
        Some("10.0.0.1"),
    )
    .await
    .expect("audit");
    let app = app(env.state.clone());
    let (status, body, _) = get(&app, "/admin/audit").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("tester"));
    assert!(body.contains("&#60;script&#62;") || body.contains("&lt;script&gt;"));
    assert!(!body.contains("<script>alert"));
}

#[tokio::test]
async fn unknown_blob_hash_is_404_with_chrome() {
    let env = env().await;
    let app = app(env.state.clone());
    let (status, body, _) = get(&app, "/admin/integrity/blobs/deadbeef").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("data-theme=\"light\""));
    assert!(body.contains("Skip to content"));
    assert!(body.contains("Not found"));
    assert!(body.contains("deadbeef"));
}

#[tokio::test]
async fn blob_page_uses_real_identity_and_tier_names() {
    let env = env().await;
    let hash = seed_item(&env, b"hello blob", "hello.txt").await;
    let app = app(env.state.clone());
    let (status, body, _) = get(&app, &format!("/admin/integrity/blobs/{}", &hash[..8])).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(&hash), "full BLAKE3 identity is shown");
    assert!(body.contains("10 B"), "real byte size is shown");
    assert!(body.contains("hot"), "real tier name is shown");
    assert!(body.contains("hello.txt"), "real referencing item is shown");
    assert!(!body.contains("nightowl"), "no fixture blob leaks in");
    assert!(!body.contains("9c02a1…7de7"), "no fixture hash leaks in");
    assert!(!body.contains("2.1 GiB"), "no fixture size leaks in");
}

#[tokio::test]
async fn overview_counts_real_items_and_bytes() {
    let env = env().await;
    seed_item(&env, b"aaaaaaaaaa", "One").await;
    seed_item(&env, b"bbbbbbbbbbbbbbbbbbbb", "Two").await;
    seed_item(&env, b"cccccccccccccccccccccccccccccc", "Three").await;
    let app = app(env.state.clone());
    let (status, body, _) = get(&app, "/admin").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Items"));
    assert!(body.contains(">3<"), "item count is real");
    assert!(body.contains("60 B"), "byte total is real and non-zero");
    assert!(!body.contains("48,213"), "no fixture item count");
}

#[tokio::test]
async fn job_detail_retry_and_cancel_forms_work() {
    let env = env().await;
    let id = env
        .queue
        .enqueue("preview_render", &serde_json::json!({"item": "01ABC"}), 0)
        .await
        .expect("enqueue");
    env.queue
        .fail(&id, "pdftotext timed out")
        .await
        .expect("fail");
    let app = app(env.state.clone());

    let (status, body, _) = get(&app, &format!("/admin/jobs?job={id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("preview_render"));
    assert!(body.contains(&id));
    assert!(body.contains("pdftotext timed out"));
    assert!(body.contains(&format!("/admin/jobs/{id}/retry")));

    let (status, headers) = post_form(
        &app,
        &format!("/admin/jobs/{id}/retry"),
        &format!("next=%2Fadmin%2Fjobs%3Fjob%3D{id}"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers.get(header::LOCATION).and_then(|v| v.to_str().ok()),
        Some(format!("/admin/jobs?job={id}").as_str())
    );
    let row = env.queue.get(&id).await.expect("get").expect("job");
    assert_eq!(row.status, "queued");

    let second = env
        .queue
        .enqueue("preview_render", &serde_json::json!({"item": "01DEF"}), 0)
        .await
        .expect("enqueue");
    let (status, _) = post_form(
        &app,
        &format!("/admin/jobs/{second}/cancel"),
        &format!("next=%2Fadmin%2Fjobs%3Fjob%3D{second}"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let row = env.queue.get(&second).await.expect("get").expect("job");
    assert_eq!(row.status, "cancelled");

    let (status, body, _) = get(&app, "/admin/audit?action=job.*").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("job.retry"));
    assert!(body.contains("job.cancel"));
}

#[tokio::test]
async fn admin_ops_screens_have_honest_empty_states() {
    let env = env().await;
    let app = app(env.state.clone());

    let (status, backups, _) = get(&app, "/admin/backups").await;
    assert_eq!(status, StatusCode::OK);
    assert!(backups.contains("No backups recorded."));
    assert!(backups.contains("Backup now"));
    assert!(!backups.contains("03:00 today"));
    assert!(!backups.contains("1.4 GiB"));
    assert!(!backups.contains("412 blobs"));

    let (status, takedowns, _) = get(&app, "/admin/takedowns").await;
    assert_eq!(status, StatusCode::OK);
    assert!(takedowns.contains("No takedown requests."));
    assert!(!takedowns.contains("Static Bloom"));
    assert!(!takedowns.contains("01JD2M9X4P"));

    let (status, logs, _) = get(&app, "/admin/logs").await;
    assert_eq!(status, StatusCode::OK);
    assert!(logs.contains("No log lines match."));
    assert!(!logs.contains("live tail"));
    assert!(!logs.contains("9 lines"));

    let (status, config, _) = get(&app, "/admin/config").await;
    assert_eq!(status, StatusCode::OK);
    assert!(config.contains("Running configuration"));
    assert!(config.contains("read-only"));
    assert!(!config.contains("hunter2"));
    assert!(!config.contains("Apply safe changes"));
}

#[tokio::test]
async fn theme_query_and_cookie_and_account_theme_post() {
    let env = env().await;
    let app = app(env.state.clone());

    let (_, dark, _) = get(&app, "/admin?theme=dark").await;
    assert!(dark.contains("data-theme=\"dark\""));
    assert!(dark.contains("Switch to light theme"));

    let (_, light, _) = get(&app, "/admin?theme=light").await;
    assert!(light.contains("data-theme=\"light\""));
    assert!(light.contains("Switch to dark theme"));

    let account = account_router(env.state.clone()).merge(static_router());

    let (status, body, _) = get(&account, "/account").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("value=\"light\""));
    assert!(body.contains("value=\"dark\""));
    assert!(body.contains("value=\"system\""));
    assert!(body.contains("Authentication is disabled"));
    assert!(
        !body.contains("href=\"/preferences\""),
        "static preferences link is gone"
    );

    let (status, headers) = post_form(&account, "/account/theme", "theme=dark").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let cookie = headers
        .get(header::SET_COOKIE)
        .and_then(|value| value.to_str().ok())
        .expect("theme cookie is set by the server");
    assert!(cookie.contains("lw_theme=dark"), "{cookie}");

    let mut cookies = HeaderMap::new();
    cookies.insert(header::COOKIE, "lw_theme=dark".parse().expect("cookie"));
    let (_, with_cookie, _) = get_with(&account, "/account", cookies.clone()).await;
    assert!(with_cookie.contains("data-theme=\"dark\""));
    assert!(with_cookie.contains("value=\"dark\" checked"));

    let (status, _, headers) = get(&account, "/preferences").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers.get(header::LOCATION).and_then(|v| v.to_str().ok()),
        Some("/account")
    );
    let (status, headers) = post_form(&account, "/preferences", "theme=dark").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers.get(header::LOCATION).and_then(|v| v.to_str().ok()),
        Some("/account")
    );

    let (_, with_cookie, _) = get_with(&app, "/admin", cookies).await;
    assert!(with_cookie.contains("data-theme=\"dark\""));
}

#[tokio::test]
async fn every_internal_href_is_routable() {
    let env = env().await;
    seed_item(&env, b"seed", "Seed item").await;
    let app = app(env.state.clone());
    for route in ROUTES {
        let (_, body, _) = get(&app, route).await;
        for href in hrefs(&body) {
            if !href.starts_with('/') {
                continue;
            }
            let path = href.split(['?', '#']).next().unwrap_or(&href);
            let known = ROUTES.contains(&path)
                || CORE_HREFS.contains(&path)
                || path.starts_with("/admin/integrity/blobs/")
                || path.starts_with("/admin/users/")
                || path.starts_with("/admin/jobs/")
                || path.starts_with("/items/")
                || path.starts_with("/git/")
                || path.starts_with("/web/")
                || path.starts_with("/torrents/")
                || path == "/oai";
            assert!(known, "{route} links to unknown path {href}");
        }
    }
}

#[tokio::test]
async fn stylesheets_are_served_and_the_design_system_is_untouched() {
    let env = env().await;
    let app = app(env.state.clone());
    let (status, body, headers) = get(&app, "/static/design-system.css").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/css; charset=utf-8")
    );
    assert!(body.contains("--paper-0: #f4f1ea"), "light tokens present");
    assert!(body.contains("--paper-0: #171512"), "dark tokens present");
    assert!(
        body.contains("--o-torrent-fg"),
        "torrent origin tokens present"
    );
    assert!(body.len() > 20_000, "stylesheets look truncated");

    let (status, shard, _) = get(&app, "/static/shard.css").await;
    assert_eq!(status, StatusCode::OK);
    assert!(shard.contains(".meter-ctl"));
    assert!(
        !shard.contains('#') && !shard.contains("rgb("),
        "shard.css may only use design tokens"
    );

    let (_, page, _) = get(&app, "/admin").await;
    assert!(
        page.contains("/static/design-system.css") && page.contains("/static/shard.css"),
        "every page loads both stylesheets"
    );
}

fn hrefs(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(index) = rest.find("href=\"") {
        rest = &rest[index + "href=\"".len()..];
        match rest.find('"') {
            Some(end) => {
                out.push(rest[..end].to_string());
                rest = &rest[end + 1..];
            }
            None => break,
        }
    }
    out
}

#[tokio::test]
async fn users_page_is_real_and_forms_create_tokens_and_set_visibility() {
    let env = env().await;
    let app = app(env.state.clone());

    let (status, body, _) = get(&app, "/admin/users").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("No users exist yet."));
    assert!(body.contains("Create user"));
    assert!(!body.contains("not implemented"));
    assert!(!body.contains("Phase 5"));
    assert!(!body.contains("No account data is shown"));
    assert!(!body.contains("Collection visibility"));

    let (status, _) = post_form(
        &app,
        "/admin/users",
        "username=archivist&password=correct+horse+battery&role=admin&quota_gib=5&next=%2Fadmin%2Fusers",
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    let id: String =
        localwayback_core::db::query_scalar("SELECT id FROM users WHERE username = 'archivist'")
            .fetch_one(&env.state.pool)
            .await
            .expect("created user");
    // Old selected-user URL redirects to the detail page.
    let (status, _, headers) = get(&app, &format!("/admin/users?user={id}")).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers.get(header::LOCATION).and_then(|v| v.to_str().ok()),
        Some(format!("/admin/users/{id}").as_str())
    );
    let (status, body, _) = get(&app, &format!("/admin/users/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("archivist"));
    assert!(body.contains("5.00 GiB"));
    assert!(body.contains("API tokens"));
    assert!(body.contains("name=\"disabled\""), "single disable control");
    assert!(!body.contains("/delete\""), "no duplicate Disable button");
    assert!(!body.contains("Collection visibility"));
    assert!(!body.contains("No users exist yet."));

    let (status, list, _) = get(&app, "/admin/users").await;
    assert_eq!(status, StatusCode::OK);
    assert!(list.contains(&format!("href=\"/admin/users/{id}\"")));
    assert!(!list.contains("Collection visibility"));
    assert!(!list.contains("API tokens</h2>"));

    let (status, body) = post_form_body(
        &app,
        &format!("/admin/users/{id}/tokens"),
        "name=nightly&scopes=read%2Cwrite&expires_in_days=30",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("lwb_"), "raw token is shown once");
    assert!(body.contains("Copy this value now"));

    let token_id: String = localwayback_core::db::query_scalar(
        "SELECT id FROM api_tokens WHERE user_id = ? AND name = 'nightly'",
    )
    .bind(&id)
    .fetch_one(&env.state.pool)
    .await
    .expect("token row");
    let (status, _) = post_form(
        &app,
        &format!("/admin/users/{id}/tokens/{token_id}/delete"),
        &format!("next=%2Fadmin%2Fusers%2F{id}%23tokens"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    collections::create(&env.state.pool, "photos", "Photos", None, None, "public")
        .await
        .expect("collection");
    // The old collection-visibility and delete UI endpoints are gone; the
    // collections page and the admin API own those operations now.
    let (status, _) = post_form(
        &app,
        "/admin/users/collections/photos",
        "visibility=private&next=%2Fadmin%2Fusers",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = post_form(&app, &format!("/admin/users/{id}/delete"), "").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn old_admin_urls_redirect_to_new_locations() {
    let env = env().await;
    let app = app(env.state.clone());
    let (status, _) = post_form(
        &app,
        "/admin/users",
        "username=archivist&password=correct+horse+battery&role=admin&quota_gib=",
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let id: String =
        localwayback_core::db::query_scalar("SELECT id FROM users WHERE username = 'archivist'")
            .fetch_one(&env.state.pool)
            .await
            .expect("created user");
    let hash = "a".repeat(64);
    let too_long = format!("/admin/blobs/{}", "a".repeat(65));
    for bad in [
        "/admin/blobs/abc".to_string(),
        "/admin/blobs/not-hex".to_string(),
        too_long,
    ] {
        let (status, body, _) = get(&app, &bad).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{bad}: {body}");
    }
    for (old, new) in [
        (
            "/admin/blobs".to_string(),
            "/admin/integrity/blobs".to_string(),
        ),
        (
            "/admin/at-risk?format=flash".to_string(),
            "/admin/integrity/at-risk?format=flash".to_string(),
        ),
        (
            "/admin/notifications".to_string(),
            "/admin/integrity/notifications".to_string(),
        ),
        ("/admin/torrents".to_string(), "/torrents/setup".to_string()),
        (
            "/jobs?status=failed".to_string(),
            "/admin/jobs?status=failed".to_string(),
        ),
        (
            "/admin/blobs/latest".to_string(),
            "/admin/integrity/blobs/latest".to_string(),
        ),
        (
            "/admin/blobs/deadbeef".to_string(),
            "/admin/integrity/blobs/deadbeef".to_string(),
        ),
        (
            format!("/admin/blobs/{hash}"),
            format!("/admin/integrity/blobs/{hash}"),
        ),
    ] {
        let (status, body, headers) = get(&app, &old).await;
        assert!(
            status.is_redirection(),
            "{old} should redirect, got {status}"
        );
        assert_eq!(
            headers.get(header::LOCATION).and_then(|v| v.to_str().ok()),
            Some(new.as_str()),
            "{old} -> {new}: {body}"
        );
    }
    let (status, _, headers) = get(&app, &format!("/admin/users?user={id}")).await;
    assert!(status.is_redirection());
    assert_eq!(
        headers.get(header::LOCATION).and_then(|v| v.to_str().ok()),
        Some(format!("/admin/users/{id}").as_str())
    );
}

#[tokio::test]
async fn failed_admin_forms_render_the_console_with_a_way_back() {
    let env = env().await;
    let app = app(env.state.clone());

    // The first admin account exists, so the last-admin guard applies.
    let (status, _) = post_form(
        &app,
        "/admin/users",
        "username=onlyadmin&password=correct+horse+battery&role=admin&quota_gib=",
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let id: String =
        localwayback_core::db::query_scalar("SELECT id FROM users WHERE username = 'onlyadmin'")
            .fetch_one(&env.state.pool)
            .await
            .expect("created user");

    let (status, body) = post_form_body(
        &app,
        &format!("/admin/users/{id}/update"),
        "role=viewer&quota_gib=",
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        body.contains("<!doctype html>"),
        "error keeps the page chrome"
    );
    assert!(body.contains("Skip to content"));
    assert!(body.contains("cannot disable or demote the last enabled admin"));
    assert!(body.contains("data-history-back"), "a back link is offered");
    assert!(body.contains("href=\"/admin\""));

    // Hostile text in an error is escaped.
    let (status, body) = post_form_body(
        &app,
        "/admin/users/%3Cscript%3Ealert(1)%3C%2Fscript%3E/update",
        "role=viewer&quota_gib=",
    )
    .await;
    assert!(status.is_client_error(), "{status}");
    assert!(!body.contains("<script>alert"), "{body}");
}

#[tokio::test]
async fn integrity_page_gives_parity_its_own_panel_and_blob_page_has_no_stale_copy() {
    let env = env().await;
    let app = app(env.state.clone());
    let (status, body, _) = get(&app, "/admin/integrity").await;
    assert_eq!(status, StatusCode::OK);
    let at_risk = body.find("At-risk formats</h2>").expect("at-risk panel");
    let parity = body.find("Parity sets</h2>").expect("parity panel");
    let between = &body[at_risk..parity];
    assert!(
        between.contains("</section>"),
        "the at-risk panel closes before the parity panel opens"
    );
    assert!(
        body.contains("Blob inspector"),
        "parity links to blob inspector"
    );
    let (_, overview, _) = get(&app, "/admin").await;
    assert!(!overview.contains("action=\"/admin/integrity/scrub\""));
    assert!(!overview.contains("action=\"/admin/integrity/doctor\""));
    assert!(overview.contains("href=\"/admin/integrity\""));
    assert!(!overview.contains("Replica problems</h2>"));

    let data = b"inspect me";
    seed_item(&env, data, "inspect.txt").await;
    let hash = blake3::hash(data).to_hex().to_string();
    let (status, body, _) = get(&app, &format!("/admin/integrity/blobs/{hash}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("Not implemented"));
    assert!(!body.contains("Phase 5"));
}

#[tokio::test]
async fn crawl_seed_form_validates_and_rejects_cli_only_kinds() {
    let env = env().await;
    let app = app(env.state.clone());
    let long_url = format!("url={}&kind=url", "a".repeat(2049));
    let long_name = format!(
        "url=https%3A%2F%2Fexample.org&kind=url&name={}",
        "a".repeat(121)
    );
    for (body, needle) in [
        ("url=&name=&kind=url", "A seed URL is required."),
        (
            "url=https%3A%2F%2Fexample.org&kind=nonsense",
            "unknown SeedKind",
        ),
        (
            "url=https%3A%2F%2Fexample.org&kind=url&schedule=bad%20cron",
            "must be an alias or 5 fields",
        ),
        (
            "url=https%3A%2F%2Fexample.org&kind=manifest",
            "only available from the CLI",
        ),
        (
            "url=https%3A%2F%2Fexample.org&kind=local_list",
            "only available from the CLI",
        ),
        (long_url.as_str(), "2048 characters"),
        (long_name.as_str(), "120 characters"),
    ] {
        let (status, response) = post_form_body(&app, "/admin/crawl/seeds", body).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{body}: {response}"
        );
        assert!(response.contains(needle), "{body}: {response}");
    }
}

#[tokio::test]
async fn a_website_can_be_added_started_stopped_and_removed() {
    let env = env().await;
    let mut config = (*env.state.config).clone();
    config.crawl.enabled = true;
    let data_dir = config.storage.data_dir.clone();
    let ingest = IngestService::new(
        env.state.pool.clone(),
        env.state.router.clone(),
        &data_dir,
        config.uploads.clone(),
    )
    .expect("ingest");
    let state = AppState::new(
        env.state.pool.clone(),
        env.state.router.clone(),
        ingest,
        Arc::new(config),
        data_dir,
        false,
        Some(env.queue.clone()),
        None,
    );
    let app = router(state.clone()).merge(static_router());
    let (status, body) = post_form_body(
        &app,
        "/admin/crawl/seeds",
        "url=http%3A%2F%2F93.184.216.34%2Fdocs%2F&kind=url&max_pages=50&max_depth=3&repeat=%40daily&then=run",
    )
    .await;
    assert!(status.is_redirection(), "{status}: {body}");
    let pool = &env.state.pool;
    let seeds = localwayback_crawl::repo::list_seeds(pool)
        .await
        .expect("seeds");
    assert_eq!(seeds.len(), 1);
    assert_eq!(seeds[0].schedule_cron.as_deref(), Some("@daily"));
    let scope: serde_json::Value = serde_json::from_str(&seeds[0].scope_json).expect("scope");
    assert_eq!(scope["max_pages"], 50);
    assert_eq!(scope["max_depth"], 3);

    let (_, page, _) = get(&app, "/admin/crawl").await;
    assert!(page.contains("data-live-active"), "the crawl shows as live");
    let run = page
        .split("/admin/crawl/runs/")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("run link")
        .to_string();
    let (status, detail, _) = get(&app, &format!("/admin/crawl/runs/{run}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(detail.contains("93.184.216.34/docs"), "{detail}");

    let remove = format!("/admin/crawl/seeds/{}/delete", seeds[0].id);
    let (status, _) = post_form_body(&app, &remove, "").await;
    assert!(status.is_client_error(), "not while it runs: {status}");
    let (status, _) = post_form_body(&app, &format!("/admin/crawl/runs/{run}/cancel"), "").await;
    assert!(status.is_redirection(), "{status}");
    let (status, _) = post_form_body(&app, &remove, "").await;
    assert!(status.is_redirection(), "{status}");
    assert!(
        localwayback_crawl::repo::list_seeds(pool)
            .await
            .expect("seeds")
            .is_empty()
    );
    let (status, _, _) = get(&app, "/admin/crawl/runs/01HZZZZZZZZZZZZZZZZZZZZZZZ").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn blob_inspector_creates_parity_and_integrity_keeps_raw_under_advanced() {
    let env = env().await;
    let mut config = (*env.state.config).clone();
    config.parity.enabled = true;
    // rebuild state with parity enabled
    let data_dir = config.storage.data_dir.clone();
    let ingest = IngestService::new(
        env.state.pool.clone(),
        env.state.router.clone(),
        &data_dir,
        config.uploads.clone(),
    )
    .expect("ingest");
    let state = AppState::new(
        env.state.pool.clone(),
        env.state.router.clone(),
        ingest,
        Arc::new(config),
        data_dir,
        false,
        Some(env.queue.clone()),
        None,
    );
    let app_with_parity = router(state.clone()).merge(static_router());
    let hash = seed_item(&env, b"parity me", "parity.txt").await;
    let (status, body, _) = get(&app_with_parity, &format!("/admin/integrity/blobs/{hash}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Create parity"));
    assert!(body.contains(&format!("name=\"blob_hash\" value=\"{hash}\"")));
    assert!(body.contains("action=\"/admin/integrity/parity\""));

    let (status, body, _) = get(&app_with_parity, "/admin/integrity").await;
    assert_eq!(status, StatusCode::OK);
    let advanced = body.find("<details>").expect("advanced details");
    let raw = body.find("id=\"parity-blob\"").expect("raw input");
    assert!(advanced < raw, "raw blob input lives under Advanced");
    assert!(body.contains("Create a parity set from the <a href=\"/admin/integrity/blobs\">"));
}
