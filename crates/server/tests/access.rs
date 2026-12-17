//! Visibility, ownership and audit attribution over the mounted application
//! with authentication enabled.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use localwayback_app::AppState;
use localwayback_auth::{create_token, hash_password};
use localwayback_core::config::{Config, DatabaseConfig, ServerConfig};
use localwayback_core::jobs::JobQueue;
use localwayback_core::jobs::runner::execute_job;
use localwayback_core::repos::{audit, users};
use localwayback_core::{db, search};
use localwayback_ingest::IngestRequest;
use localwayback_server::{ServeSettings, build_app};
use localwayback_storage::StorageRouter;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";

struct Fixture {
    _dir: TempDir,
    state: Arc<AppState>,
    app: Router,
    queue: Arc<JobQueue>,
}

async fn fixture(customize: impl FnOnce(&mut Config)) -> Fixture {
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
    customize(&mut config);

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
    let auth_enabled = config.auth.enabled;
    let queue = Arc::new(JobQueue::new(
        pool.clone(),
        "test",
        std::time::Duration::from_secs(60),
    ));
    let state = AppState::new(
        pool,
        router,
        ingest,
        Arc::new(config),
        data_dir,
        auth_enabled,
        Some(queue.clone()),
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
        queue,
    }
}

/// A user plus a bearer token with the scopes its role normally carries.
async fn user_token(state: &AppState, name: &str, role: &str, scope: &str) -> String {
    let hash = hash_password(PASSWORD).expect("hash").into_string();
    let id = users::create(&state.pool, name, Some(&hash), role)
        .await
        .expect("user");
    create_token(&state.pool, &id, "test", &[scope.to_string()], None)
        .await
        .expect("token")
        .token
}

async fn call(
    app: &Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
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
    let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn status_of(app: &Router, method: &str, path: &str, token: Option<&str>) -> StatusCode {
    call(app, method, path, token, None).await.0
}

async fn ingest(state: &AppState, title: &str, bytes: &[u8]) -> String {
    state
        .ingest
        .ingest_stream(
            Box::pin(std::io::Cursor::new(bytes.to_vec())),
            IngestRequest {
                title: Some(title.to_string()),
                size_hint: Some(bytes.len() as u64),
                tags: vec!["topic:audit".to_string()],
                ..IngestRequest::new(format!("{title}.txt"))
            },
        )
        .await
        .expect("ingest")
        .item_id
}

struct Items {
    public: String,
    private: String,
    embargoed: String,
    unlisted: String,
}

async fn seed_items(state: &AppState) -> Items {
    let items = Items {
        public: ingest(state, "needle public", b"public bytes").await,
        private: ingest(state, "needle private", b"private bytes").await,
        embargoed: ingest(state, "needle embargoed", b"embargoed bytes").await,
        unlisted: ingest(state, "needle unlisted", b"unlisted bytes").await,
    };
    let future = localwayback_core::ids::now_ms() + 3_600_000;
    localwayback_core::db::query("UPDATE items SET visibility = 'private' WHERE id = ?")
        .bind(&items.private)
        .execute(&state.pool)
        .await
        .expect("private");
    localwayback_core::db::query("UPDATE items SET embargo_until = ? WHERE id = ?")
        .bind(future)
        .bind(&items.embargoed)
        .execute(&state.pool)
        .await
        .expect("embargo");
    localwayback_core::db::query("UPDATE items SET visibility = 'unlisted' WHERE id = ?")
        .bind(&items.unlisted)
        .execute(&state.pool)
        .await
        .expect("unlisted");
    for id in [
        &items.public,
        &items.private,
        &items.embargoed,
        &items.unlisted,
    ] {
        search::refresh_item(&state.pool, id).await.expect("fts");
    }
    items
}

fn ids_of(list: &Value) -> Vec<String> {
    list["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["id"].as_str().expect("id").to_string())
        .collect()
}

#[tokio::test]
async fn anonymous_readers_get_404_for_private_and_embargoed_items_everywhere() {
    let fixture = fixture(|_| {}).await;
    let items = seed_items(&fixture.state).await;
    let app = &fixture.app;

    for hidden in [&items.private, &items.embargoed] {
        for path in [
            format!("/api/v1/items/{hidden}"),
            format!("/api/v1/items/{hidden}/raw"),
            format!("/api/v1/items/{hidden}/download"),
            format!("/api/v1/items/{hidden}/tags"),
            format!("/api/v1/items/{hidden}/collections"),
            format!("/api/v1/items/{hidden}/preview/thumb256"),
            format!("/items/{hidden}"),
        ] {
            assert_eq!(
                status_of(app, "GET", &path, None).await,
                StatusCode::NOT_FOUND,
                "{path}"
            );
        }
        let range = Request::get(format!("/api/v1/items/{hidden}/raw"))
            .header(header::RANGE, "bytes=0-3")
            .body(Body::empty())
            .expect("request");
        let response = app.clone().oneshot(range).await.expect("range");
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "range download");
        let head = app
            .clone()
            .oneshot(
                Request::head(format!("/api/v1/items/{hidden}/raw"))
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("head");
        assert_eq!(head.status(), StatusCode::NOT_FOUND, "HEAD");
    }

    // Same body as a genuinely missing item: existence is not leaked.
    let (_, missing) = call(app, "GET", "/api/v1/items/NOSUCHITEM", None, None).await;
    let (_, hidden) = call(
        app,
        "GET",
        &format!("/api/v1/items/{}", items.private),
        None,
        None,
    )
    .await;
    assert_eq!(missing["title"], hidden["title"]);
    assert_eq!(missing["status"], hidden["status"]);

    // Public items still work, including ranged downloads.
    assert_eq!(
        status_of(app, "GET", &format!("/api/v1/items/{}", items.public), None).await,
        StatusCode::OK
    );
    let response = app
        .clone()
        .oneshot(
            Request::get(format!("/api/v1/items/{}/raw", items.public))
                .header(header::RANGE, "bytes=0-3")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("range");
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
}

#[tokio::test]
async fn unlisted_is_readable_by_id_but_absent_from_lists_and_search() {
    let fixture = fixture(|_| {}).await;
    let items = seed_items(&fixture.state).await;
    let app = &fixture.app;

    assert_eq!(
        status_of(
            app,
            "GET",
            &format!("/api/v1/items/{}", items.unlisted),
            None
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        status_of(
            app,
            "GET",
            &format!("/api/v1/items/{}/download", items.unlisted),
            None
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        status_of(app, "GET", &format!("/items/{}", items.unlisted), None).await,
        StatusCode::OK
    );

    let (_, list) = call(app, "GET", "/api/v1/items", None, None).await;
    assert_eq!(ids_of(&list), vec![items.public.clone()]);

    let (_, found) = call(app, "GET", "/api/v1/search?q=needle", None, None).await;
    assert_eq!(found["total"], 1);
    assert_eq!(ids_of(&found), vec![items.public.clone()]);
    let counted: i64 = found["facets"]["tags"]
        .as_array()
        .expect("tag facets")
        .iter()
        .map(|tag| tag["count"].as_i64().unwrap_or(0))
        .sum();
    assert_eq!(counted, 1, "facets only count listed items");

    let (_, tags) = call(app, "GET", "/api/v1/tags", None, None).await;
    assert_eq!(tags["tags"][0]["count"], 1);
    assert_eq!(
        status_of(app, "GET", "/tags/topic:audit", None).await,
        StatusCode::OK
    );
    let html = app
        .clone()
        .oneshot(
            Request::get("/search?q=needle")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("search page");
    let bytes = axum::body::to_bytes(html.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body");
    let page = String::from_utf8_lossy(&bytes);
    assert!(page.contains(&format!("/items/{}", items.public)));
    for hidden in [&items.private, &items.unlisted, &items.embargoed] {
        assert!(
            !page.contains(&format!("/items/{hidden}")),
            "{hidden} leaked"
        );
    }
}

#[tokio::test]
async fn admin_and_curator_see_everything_viewer_and_uploader_do_not() {
    let fixture = fixture(|_| {}).await;
    let items = seed_items(&fixture.state).await;
    let app = &fixture.app;
    let admin = user_token(&fixture.state, "root", "admin", "admin").await;
    let curator = user_token(&fixture.state, "carol", "curator", "write").await;
    let uploader = user_token(&fixture.state, "ursula", "uploader", "write").await;
    let viewer = user_token(&fixture.state, "vic", "viewer", "read").await;

    for token in [&admin, &curator] {
        for id in [&items.private, &items.embargoed, &items.unlisted] {
            assert_eq!(
                status_of(app, "GET", &format!("/api/v1/items/{id}"), Some(token)).await,
                StatusCode::OK
            );
            assert_eq!(
                status_of(app, "GET", &format!("/api/v1/items/{id}/raw"), Some(token)).await,
                StatusCode::OK
            );
        }
        let (_, list) = call(app, "GET", "/api/v1/items", Some(token), None).await;
        assert_eq!(ids_of(&list).len(), 4);
    }
    for token in [&uploader, &viewer] {
        for id in [&items.private, &items.embargoed] {
            assert_eq!(
                status_of(app, "GET", &format!("/api/v1/items/{id}"), Some(token)).await,
                StatusCode::NOT_FOUND
            );
        }
        let (_, list) = call(app, "GET", "/api/v1/items", Some(token), None).await;
        assert_eq!(ids_of(&list).len(), 1);
    }
}

#[tokio::test]
async fn uploaders_cannot_edit_items_curators_can() {
    let fixture = fixture(|_| {}).await;
    let items = seed_items(&fixture.state).await;
    let app = &fixture.app;
    let uploader = user_token(&fixture.state, "ursula", "uploader", "write").await;
    let curator = user_token(&fixture.state, "carol", "curator", "write").await;
    let path = format!("/api/v1/items/{}", items.public);

    for (method, suffix, body) in [
        ("PATCH", "", Some(json!({"title": "defaced"}))),
        ("POST", "/pin", None),
        ("POST", "/tags", Some(json!({"tag": "x:y"}))),
        ("DELETE", "", None),
    ] {
        let (status, _) = call(
            app,
            method,
            &format!("{path}{suffix}"),
            Some(&uploader),
            body,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {suffix}");
    }
    let (status, updated) = call(
        app,
        "PATCH",
        &path,
        Some(&curator),
        Some(json!({"title": "renamed"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["title"], "renamed");

    // Creating things stays an uploader action.
    let (status, _) = call(
        app,
        "POST",
        "/api/v1/collections",
        Some(&uploader),
        Some(json!({"slug": "mine", "name": "Mine"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
}

#[tokio::test]
async fn uploads_belong_to_the_creating_user() {
    let fixture = fixture(|_| {}).await;
    let app = &fixture.app;
    let alice = user_token(&fixture.state, "alice", "uploader", "write").await;
    let bob = user_token(&fixture.state, "bob", "uploader", "write").await;
    let admin = user_token(&fixture.state, "root", "admin", "admin").await;

    let (status, created) = call(
        app,
        "POST",
        "/api/v1/uploads",
        Some(&alice),
        Some(json!({"filename": "a.bin", "size_hint": 10})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["upload_id"].as_str().expect("id").to_string();
    let owner: Option<String> =
        localwayback_core::db::query_scalar("SELECT user_id FROM uploads WHERE id = ?")
            .bind(&id)
            .fetch_one(&fixture.state.pool)
            .await
            .expect("owner");
    assert!(owner.is_some(), "uploads.user_id is set");

    let path = format!("/api/v1/uploads/{id}");
    let chunk = |token: &str| {
        let request = Request::builder()
            .method("PATCH")
            .uri(path.clone())
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_RANGE, "bytes 0-9/10")
            .body(Body::from(vec![b'x'; 10]))
            .expect("request");
        let app = app.clone();
        async move { app.oneshot(request).await.expect("response").status() }
    };

    // Bob: every verb is a 404, never a 403, so ids cannot be probed.
    assert_eq!(
        status_of(app, "GET", &path, Some(&bob)).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(chunk(&bob).await, StatusCode::NOT_FOUND);
    assert_eq!(
        status_of(app, "POST", &format!("{path}/complete"), Some(&bob)).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        status_of(app, "DELETE", &path, Some(&bob)).await,
        StatusCode::NOT_FOUND
    );

    // The owner and an admin are fine.
    assert_eq!(
        status_of(app, "GET", &path, Some(&alice)).await,
        StatusCode::OK
    );
    assert_eq!(
        status_of(app, "GET", &path, Some(&admin)).await,
        StatusCode::OK
    );
    assert_eq!(chunk(&alice).await, StatusCode::OK);
    let (status, done) = call(app, "POST", &format!("{path}/complete"), Some(&alice), None).await;
    assert_eq!(status, StatusCode::OK, "{done}");

    // Bob's attempt did not damage anything.
    let (_, state) = call(app, "GET", &path, Some(&alice), None).await;
    assert_eq!(state["state"], "complete");
}

#[tokio::test]
async fn open_session_cap_and_byte_quota_are_enforced_per_user() {
    let fixture = fixture(|config| {
        config.uploads.max_open_per_user = 2;
        config.uploads.user_quota_bytes = config.uploads.max_upload_bytes;
    })
    .await;
    let app = &fixture.app;
    let alice = user_token(&fixture.state, "alice", "uploader", "write").await;
    let bob = user_token(&fixture.state, "bob", "uploader", "write").await;
    let admin = user_token(&fixture.state, "root", "admin", "admin").await;
    let create = |name: &'static str, size: u64| json!({"filename": name, "size_hint": size});

    for name in ["1.bin", "2.bin"] {
        let (status, body) = call(
            app,
            "POST",
            "/api/v1/uploads",
            Some(&alice),
            Some(create(name, 10)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let (status, _) = call(
        app,
        "POST",
        "/api/v1/uploads",
        Some(&alice),
        Some(create("3.bin", 10)),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "third open session");

    // The cap is per user: Bob and the admin are unaffected.
    let (status, _) = call(
        app,
        "POST",
        "/api/v1/uploads",
        Some(&bob),
        Some(create("b.bin", 10)),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    for index in 0..4 {
        let (status, _) = call(
            app,
            "POST",
            "/api/v1/uploads",
            Some(&admin),
            Some(create("admin.bin", 10 + index)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "admin is exempt");
    }

    // Byte quota: Bob has declared 10 bytes; the cap is `max_upload_bytes`.
    let max = fixture.state.config.uploads.max_upload_bytes;
    let (status, body) = call(
        app,
        "POST",
        "/api/v1/uploads",
        Some(&bob),
        Some(create("huge.bin", max)),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
}

#[tokio::test]
async fn takedown_audit_rows_name_the_signed_in_admin_and_cover_shared_blobs() {
    let fixture = fixture(|_| {}).await;
    let app = &fixture.app;
    let first = ingest(&fixture.state, "dup one", b"same bytes").await;
    let second = ingest(&fixture.state, "dup two", b"same bytes").await;
    let admin = user_token(&fixture.state, "alice-admin", "admin", "admin").await;

    let (status, created) = call(
        app,
        "POST",
        "/api/v1/admin/takedowns",
        Some(&admin),
        Some(json!({"target_id": first, "requester": "claimant", "reason": "claim"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let id = created["id"].as_str().expect("id").to_string();
    let (status, applied) = call(
        app,
        "POST",
        &format!("/api/v1/admin/takedowns/{id}/apply"),
        Some(&admin),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{applied}");

    for item in [&first, &second] {
        assert_eq!(
            status_of(
                app,
                "GET",
                &format!("/api/v1/items/{item}/raw"),
                Some(&admin)
            )
            .await,
            StatusCode::NOT_FOUND,
            "{item} stopped serving"
        );
    }
    let rows = audit::for_target(&fixture.state.pool, "takedown", &id)
        .await
        .expect("audit");
    assert!(rows.len() >= 2, "{rows:?}");
    assert!(
        rows.iter().all(|row| row.actor == "alice-admin"),
        "audit actor is the signed-in user: {rows:?}"
    );
    let decided: Option<String> =
        localwayback_core::db::query_scalar("SELECT decided_by FROM takedowns WHERE id = ?")
            .bind(&id)
            .fetch_one(&fixture.state.pool)
            .await
            .expect("decided_by");
    assert_eq!(decided.as_deref(), Some("alice-admin"));
}

#[tokio::test]
async fn single_operator_mode_is_audited_as_the_explicit_operator() {
    // auth.enabled = false: everyone is the operator, named "admin" on purpose.
    let fixture = fixture(|config| config.auth.enabled = false).await;
    let app = &fixture.app;
    let item = ingest(&fixture.state, "solo", b"solo bytes").await;
    let (status, created) = call(
        app,
        "POST",
        "/api/v1/admin/takedowns",
        None,
        Some(json!({"target_id": item, "requester": "c", "reason": "r"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let id = created["id"].as_str().expect("id");
    let rows = audit::for_target(&fixture.state.pool, "takedown", id)
        .await
        .expect("audit");
    assert!(
        rows.iter()
            .all(|row| row.actor == localwayback_auth::SINGLE_OPERATOR)
    );
    // Private items stay reachable for the operator, so the demo keeps working.
    let other = ingest(&fixture.state, "solo two", b"solo two").await;
    localwayback_core::db::query("UPDATE items SET visibility = 'private' WHERE id = ?")
        .bind(&other)
        .execute(&fixture.state.pool)
        .await
        .expect("private");
    assert_eq!(
        status_of(app, "GET", &format!("/api/v1/items/{other}"), None).await,
        StatusCode::OK
    );
}

fn warc_record(uri: &str, body: &str) -> String {
    let content = format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n{body}");
    format!(
        "WARC/1.0\r\nWARC-Type: response\r\nWARC-Target-URI: {uri}\r\n\
         WARC-Date: 1998-11-14T11:47:02Z\r\n\
         Content-Type: application/http; msgtype=response\r\n\
         Content-Length: {}\r\n\r\n{content}\r\n\r\n",
        content.len()
    )
}

async fn create_upload(
    app: &Router,
    token: &str,
    filename: &str,
    bytes: &[u8],
) -> (String, StatusCode) {
    let (status, created) = call(
        app,
        "POST",
        "/api/v1/uploads",
        Some(token),
        Some(json!({ "filename": filename, "size_hint": bytes.len() })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["upload_id"].as_str().expect("id").to_string();
    let request = Request::builder()
        .method("PATCH")
        .uri(format!("/api/v1/uploads/{id}"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(
            header::CONTENT_RANGE,
            format!("bytes 0-{}/{}", bytes.len() - 1, bytes.len()),
        )
        .body(Body::from(bytes.to_vec()))
        .expect("request");
    let response = app.clone().oneshot(request).await.expect("response");
    (id, response.status())
}

async fn open_upload(app: &Router, token: &str, filename: &str, size_hint: u64) -> String {
    let (status, created) = call(
        app,
        "POST",
        "/api/v1/uploads",
        Some(token),
        Some(json!({ "filename": filename, "size_hint": size_hint })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    created["upload_id"].as_str().expect("id").to_string()
}

async fn run_next_warc_job(fixture: &Fixture) {
    let job = fixture
        .queue
        .claim(localwayback_ia::WARC_INDEX, 1)
        .await
        .expect("claim")
        .expect("queued warc_index job");
    let service =
        localwayback_ia::IaService::from_ingest(fixture.state.ingest.clone()).expect("ia");
    let handler = localwayback_ia::jobs::WarcIndexHandler::new(service);
    execute_job(
        fixture.queue.clone(),
        handler,
        job,
        CancellationToken::new(),
    )
    .await;
}

async fn item_count(state: &AppState) -> i64 {
    localwayback_core::db::query_scalar("SELECT COUNT(*) FROM items")
        .fetch_one(&state.pool)
        .await
        .expect("items")
}

async fn capture_count(state: &AppState, source_ref: &str) -> i64 {
    localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM web_captures WHERE source_type = 'local_warc' AND source_ref = ?",
    )
    .bind(source_ref)
    .fetch_one(&state.pool)
    .await
    .expect("captures")
}

#[tokio::test]
async fn chunked_warc_upload_queues_job_and_reuses_duplicates() {
    let fixture = fixture(|_| {}).await;
    let app = &fixture.app;
    let alice = user_token(&fixture.state, "alice", "uploader", "write").await;
    let warc = format!(
        "{}{}",
        warc_record("http://example.org/one", "first"),
        warc_record("http://example.org/two", "second")
    );

    let (id, patch_status) = create_upload(app, &alice, "chunked.warc", warc.as_bytes()).await;
    assert_eq!(patch_status, StatusCode::OK);
    let path = format!("/api/v1/uploads/{id}/warc");
    let (status, queued) = call(app, "POST", &path, Some(&alice), Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{queued}");
    let job_id = queued["job_id"].as_str().expect("job id").to_string();
    let item_id = queued["item_id"].as_str().expect("item").to_string();
    assert_eq!(queued["filename"], "chunked.warc");
    let bound: Option<String> =
        localwayback_core::db::query_scalar("SELECT warc_job_id FROM uploads WHERE id = ?")
            .bind(&id)
            .fetch_one(&fixture.state.pool)
            .await
            .expect("bound job");
    assert_eq!(bound.as_deref(), Some(job_id.as_str()));
    let jobs_for_kind: i64 =
        localwayback_core::db::query_scalar("SELECT COUNT(*) FROM jobs WHERE kind = 'warc_index'")
            .fetch_one(&fixture.state.pool)
            .await
            .expect("jobs");
    assert_eq!(jobs_for_kind, 1);

    let (status, state) = call(app, "GET", &path, Some(&alice), None).await;
    assert_eq!(status, StatusCode::OK, "{state}");
    assert_eq!(state["status"], "queued");
    assert_eq!(state["job_id"], job_id);

    run_next_warc_job(&fixture).await;

    let (status, state) = call(app, "GET", &path, Some(&alice), None).await;
    assert_eq!(status, StatusCode::OK, "{state}");
    assert_eq!(state["status"], "succeeded");
    assert_eq!(state["item_id"], item_id);
    assert_eq!(state["records"], 2);
    assert_eq!(state["responses"], 2);

    let origin: (String, String) =
        localwayback_core::db::query_as("SELECT origin, source_type FROM items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(&fixture.state.pool)
            .await
            .expect("origin");
    assert_eq!(
        origin,
        ("warc_import".to_string(), "warc_import".to_string())
    );
    assert_eq!(capture_count(&fixture.state, "chunked.warc").await, 2);
    assert_eq!(item_count(&fixture.state).await, 1);

    // A second trigger returns the same job and creates nothing new.
    let (status, again) = call(app, "POST", &path, Some(&alice), Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["job_id"], job_id);
    let jobs_for_kind: i64 =
        localwayback_core::db::query_scalar("SELECT COUNT(*) FROM jobs WHERE kind = 'warc_index'")
            .fetch_one(&fixture.state.pool)
            .await
            .expect("jobs");
    assert_eq!(jobs_for_kind, 1, "one job under two sequential triggers");
    assert_eq!(item_count(&fixture.state).await, 1);
    assert_eq!(capture_count(&fixture.state, "chunked.warc").await, 2);

    // Re-uploading the same filename+bytes reuses the existing item.
    let (second_upload, patch_status) =
        create_upload(app, &alice, "chunked.warc", warc.as_bytes()).await;
    assert_eq!(patch_status, StatusCode::OK);
    let second_path = format!("/api/v1/uploads/{second_upload}/warc");
    let (status, second) = call(app, "POST", &second_path, Some(&alice), Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["item_id"], item_id);
    assert_ne!(second["job_id"], job_id);
    assert_eq!(item_count(&fixture.state).await, 1);
    run_next_warc_job(&fixture).await;
    assert_eq!(item_count(&fixture.state).await, 1);
    assert_eq!(capture_count(&fixture.state, "chunked.warc").await, 2);
    let imported: (String, String) = localwayback_core::db::query_as(
        "SELECT item_id, blob_hash FROM warc_imports WHERE filename = 'chunked.warc'",
    )
    .fetch_one(&fixture.state.pool)
    .await
    .expect("warc import");
    assert_eq!(imported.0, item_id);
    let capture_item: String = localwayback_core::db::query_scalar(
        "SELECT warc_item_id FROM web_captures WHERE source_ref = 'chunked.warc' LIMIT 1",
    )
    .fetch_one(&fixture.state.pool)
    .await
    .expect("capture item");
    assert_eq!(capture_item, item_id);
}

#[tokio::test]
async fn chunked_warc_gzip_upload_indexes_records() {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;

    let fixture = fixture(|_| {}).await;
    let app = &fixture.app;
    let alice = user_token(&fixture.state, "alice", "uploader", "write").await;
    let raw = format!(
        "{}{}",
        warc_record("http://example.org/gz-one", "one"),
        warc_record("http://example.org/gz-two", "two")
    );
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(raw.as_bytes()).expect("gzip write");
    let gz = encoder.finish().expect("gzip finish");
    let (id, patch_status) = create_upload(app, &alice, "archive.warc.gz", &gz).await;
    assert_eq!(patch_status, StatusCode::OK);
    let path = format!("/api/v1/uploads/{id}/warc");
    let (status, queued) = call(app, "POST", &path, Some(&alice), Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{queued}");
    run_next_warc_job(&fixture).await;
    let (status, state) = call(app, "GET", &path, Some(&alice), None).await;
    assert_eq!(status, StatusCode::OK, "{state}");
    assert_eq!(state["status"], "succeeded");
    assert_eq!(state["records"], 2);
    assert_eq!(capture_count(&fixture.state, "archive.warc.gz").await, 2);
}

#[tokio::test]
async fn chunked_warc_denies_and_rejects_without_orphans() {
    let fixture = fixture(|_| {}).await;
    let app = &fixture.app;
    let alice = user_token(&fixture.state, "alice", "uploader", "write").await;
    let bob = user_token(&fixture.state, "bob", "uploader", "write").await;
    let admin = user_token(&fixture.state, "root", "admin", "admin").await;
    let viewer = user_token(&fixture.state, "reader", "viewer", "read").await;
    let warc = warc_record("http://example.org/one", "first");

    let (notes, status) = create_upload(app, &alice, "notes.txt", b"not a warc").await;
    assert_eq!(status, StatusCode::OK);
    let notes_path = format!("/api/v1/uploads/{notes}/warc");
    let (status, _) = call(app, "POST", &notes_path, Some(&alice), Some(json!({}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(item_count(&fixture.state).await, 0);

    let (bad, status) = create_upload(app, &alice, "broken.warc", b"definitely not a warc").await;
    assert_eq!(status, StatusCode::OK);
    let bad_path = format!("/api/v1/uploads/{bad}/warc");
    let (status, _) = call(app, "POST", &bad_path, Some(&alice), Some(json!({}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(item_count(&fixture.state).await, 0);
    let blobs: i64 = localwayback_core::db::query_scalar("SELECT COUNT(*) FROM blobs")
        .fetch_one(&fixture.state.pool)
        .await
        .expect("blobs");
    assert_eq!(blobs, 0);

    let partial = open_upload(app, &alice, "partial.warc", warc.len() as u64).await;
    let partial_path = format!("/api/v1/uploads/{partial}/warc");
    let (status, _) = call(app, "POST", &partial_path, Some(&alice), Some(json!({}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(item_count(&fixture.state).await, 0);

    let (id, status) = create_upload(app, &alice, "owned.warc", warc.as_bytes()).await;
    assert_eq!(status, StatusCode::OK);
    let path = format!("/api/v1/uploads/{id}/warc");
    let (status, _) = call(app, "POST", &path, Some(&bob), Some(json!({}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "other user is a 404");
    let (status, _) = call(app, "POST", &path, Some(&viewer), Some(json!({}))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "read-only token denied");
    let (status, _) = call(app, "GET", &path, Some(&viewer), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "read-only status denied");
    let (status, _) = call(app, "POST", &path, None, Some(json!({}))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "anonymous denied");

    let (status, queued) = call(app, "POST", &path, Some(&admin), Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{queued}");
    assert!(queued["job_id"].is_string());
    let (status, state) = call(app, "GET", &path, Some(&alice), None).await;
    assert_eq!(status, StatusCode::OK, "{state}");
    assert_eq!(state["status"], "queued");
    assert_eq!(item_count(&fixture.state).await, 1);
}

#[tokio::test]
async fn upload_sweep_removes_only_stale_warc_temp_files() {
    let fixture = fixture(|_| {}).await;
    let dir = fixture.state.data_dir.join("tmp").join("warc");
    std::fs::create_dir_all(&dir).expect("warc temp dir");
    let stale = dir.join("stale.part");
    let fresh = dir.join("fresh.part");
    std::fs::write(&stale, b"old").expect("stale");
    std::fs::write(&fresh, b"new").expect("fresh");
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(25 * 60 * 60);
    std::fs::File::options()
        .write(true)
        .open(&stale)
        .expect("open stale")
        .set_modified(old)
        .expect("age stale");

    fixture.state.ingest.sweep_uploads().await.expect("sweep");
    assert!(!stale.exists(), "stale tmp/warc file removed");
    assert!(fresh.exists(), "fresh tmp/warc file kept");
}

#[tokio::test]
async fn chunked_warc_failed_job_can_be_retried_and_errors_are_sanitized() {
    let fixture = fixture(|_| {}).await;
    let app = &fixture.app;
    let alice = user_token(&fixture.state, "alice", "uploader", "write").await;
    let admin = user_token(&fixture.state, "root", "admin", "admin").await;
    let warc = warc_record("http://example.org/retry", "first");
    let (id, status) = create_upload(app, &alice, "retry.warc", warc.as_bytes()).await;
    assert_eq!(status, StatusCode::OK);
    let path = format!("/api/v1/uploads/{id}/warc");
    let (status, first) = call(app, "POST", &path, Some(&alice), Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let first_job = first["job_id"].as_str().expect("job").to_string();
    localwayback_core::db::query(
        "UPDATE jobs SET status = 'failed', last_error = '/secret/path.warc exploded' WHERE id = ?",
    )
    .bind(&first_job)
    .execute(&fixture.state.pool)
    .await
    .expect("fail job");

    let (status, state) = call(app, "GET", &path, Some(&alice), None).await;
    assert_eq!(status, StatusCode::OK, "{state}");
    assert_eq!(state["status"], "failed");
    let error = state["error"].as_str().expect("error");
    assert!(
        !error.contains("/secret"),
        "non-admin sees sanitized error: {error}"
    );
    let (status, admin_state) = call(app, "GET", &path, Some(&admin), None).await;
    assert_eq!(status, StatusCode::OK, "{admin_state}");
    assert_eq!(admin_state["error"], "/secret/path.warc exploded");

    let (status, retried) = call(app, "POST", &path, Some(&alice), Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{retried}");
    let retry_job = retried["job_id"].as_str().expect("job").to_string();
    assert_ne!(retry_job, first_job);
    let bound: Option<String> =
        localwayback_core::db::query_scalar("SELECT warc_job_id FROM uploads WHERE id = ?")
            .bind(&id)
            .fetch_one(&fixture.state.pool)
            .await
            .expect("bound job");
    assert_eq!(bound.as_deref(), Some(retry_job.as_str()));
    run_next_warc_job(&fixture).await;
    let (status, done) = call(app, "GET", &path, Some(&alice), None).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["status"], "succeeded");
    assert_eq!(capture_count(&fixture.state, "retry.warc").await, 1);
}

#[tokio::test]
async fn chunked_warc_does_not_reuse_an_inaccessible_item() {
    let fixture = fixture(|_| {}).await;
    let app = &fixture.app;
    let alice = user_token(&fixture.state, "alice", "uploader", "write").await;
    let bob = user_token(&fixture.state, "bob", "uploader", "write").await;
    let warc = warc_record("http://example.org/private", "first");

    let (alice_upload, status) = create_upload(app, &alice, "private.warc", warc.as_bytes()).await;
    assert_eq!(status, StatusCode::OK);
    let alice_path = format!("/api/v1/uploads/{alice_upload}/warc");
    let (status, queued) = call(app, "POST", &alice_path, Some(&alice), Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{queued}");
    let alice_item = queued["item_id"].as_str().expect("item").to_string();
    run_next_warc_job(&fixture).await;
    localwayback_core::db::query("UPDATE items SET visibility = 'private' WHERE id = ?")
        .bind(&alice_item)
        .execute(&fixture.state.pool)
        .await
        .expect("private item");

    let (bob_upload, status) = create_upload(app, &bob, "private.warc", warc.as_bytes()).await;
    assert_eq!(status, StatusCode::OK);
    let bob_path = format!("/api/v1/uploads/{bob_upload}/warc");
    let (status, queued) = call(app, "POST", &bob_path, Some(&bob), Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{queued}");
    let bob_item = queued["item_id"].as_str().expect("item").to_string();
    assert_ne!(bob_item, alice_item, "no leak or reuse of the hidden item");
    assert_eq!(item_count(&fixture.state).await, 2);
    run_next_warc_job(&fixture).await;
    assert_eq!(capture_count(&fixture.state, "private.warc").await, 1);
    let capture_item: String = localwayback_core::db::query_scalar(
        "SELECT warc_item_id FROM web_captures WHERE source_ref = 'private.warc' LIMIT 1",
    )
    .fetch_one(&fixture.state.pool)
    .await
    .expect("capture item");
    let blobs: (Option<String>, Option<String>) = localwayback_core::db::query_as(
        "SELECT (SELECT primary_blob_hash FROM items WHERE id = ?),
                (SELECT primary_blob_hash FROM items WHERE id = ?)",
    )
    .bind(&alice_item)
    .bind(&bob_item)
    .fetch_one(&fixture.state.pool)
    .await
    .expect("item blobs");
    if blobs.0 == blobs.1 {
        assert_eq!(capture_item, bob_item, "same blob may move the capture");
    } else {
        assert_eq!(capture_item, alice_item, "different blob must not steal");
    }
    let imported: String = localwayback_core::db::query_scalar(
        "SELECT item_id FROM warc_imports WHERE filename = 'private.warc'",
    )
    .fetch_one(&fixture.state.pool)
    .await
    .expect("warc import");
    assert_eq!(
        imported, alice_item,
        "Alice's import row must not be repointed"
    );
    let old_item = status_of(
        app,
        "GET",
        &format!("/api/v1/items/{alice_item}"),
        Some(&bob),
    )
    .await;
    assert_eq!(old_item, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn retry_on_a_reused_item_does_not_attach_metadata_without_edit_rights() {
    let fixture = fixture(|_| {}).await;
    let app = &fixture.app;
    let alice = user_token(&fixture.state, "alice", "uploader", "write").await;
    let bob = user_token(&fixture.state, "bob", "uploader", "write").await;
    let bob_col = localwayback_core::repos::collections::create(
        &fixture.state.pool,
        "bob-col",
        "Bob collection",
        None,
        None,
        "public",
    )
    .await
    .expect("collection");
    let warc = warc_record("http://example.org/shared", "first");

    let (alice_upload, status) = create_upload(app, &alice, "shared.warc", warc.as_bytes()).await;
    assert_eq!(status, StatusCode::OK);
    let alice_path = format!("/api/v1/uploads/{alice_upload}/warc");
    let (status, queued) = call(app, "POST", &alice_path, Some(&alice), Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{queued}");
    let alice_item = queued["item_id"].as_str().expect("item").to_string();
    run_next_warc_job(&fixture).await;

    let (status, created) = call(
        app,
        "POST",
        "/api/v1/uploads",
        Some(&bob),
        Some(json!({
            "filename": "shared.warc",
            "size_hint": warc.len(),
            "collection": "bob-col",
            "tags": ["bob:tag"],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let bob_upload = created["upload_id"].as_str().expect("upload").to_string();
    let request = Request::builder()
        .method("PATCH")
        .uri(format!("/api/v1/uploads/{bob_upload}"))
        .header(header::AUTHORIZATION, format!("Bearer {bob}"))
        .header(
            header::CONTENT_RANGE,
            format!("bytes 0-{}/{}", warc.len() - 1, warc.len()),
        )
        .body(Body::from(warc.clone()))
        .expect("request");
    let response = app.clone().oneshot(request).await.expect("response");
    assert_eq!(response.status(), StatusCode::OK);

    let bob_path = format!("/api/v1/uploads/{bob_upload}/warc");
    let (status, first) = call(app, "POST", &bob_path, Some(&bob), Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["item_id"], alice_item, "public item is reused");
    let first_job = first["job_id"].as_str().expect("job").to_string();
    localwayback_core::db::query("UPDATE jobs SET status = 'failed' WHERE id = ?")
        .bind(&first_job)
        .execute(&fixture.state.pool)
        .await
        .expect("fail job");

    let (status, retried) = call(app, "POST", &bob_path, Some(&bob), Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{retried}");
    assert_ne!(retried["job_id"], first_job);
    assert_eq!(retried["item_id"], alice_item);
    assert!(
        retried["message"].as_str().is_some(),
        "ignored metadata is documented"
    );

    let collection_links: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM item_collections WHERE item_id = ? AND collection_id = ?",
    )
    .bind(&alice_item)
    .bind(&bob_col)
    .fetch_one(&fixture.state.pool)
    .await
    .expect("collection links");
    assert_eq!(collection_links, 0);
    let tag_links: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM item_tags it JOIN tags t ON t.id = it.tag_id
         WHERE it.item_id = ? AND t.namespace = 'bob' AND t.value = 'tag'",
    )
    .bind(&alice_item)
    .fetch_one(&fixture.state.pool)
    .await
    .expect("tag links");
    assert_eq!(tag_links, 0);
}
