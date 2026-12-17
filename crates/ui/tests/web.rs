//! The Wayback screens read the real `web_captures` table and replay real
//! payloads from the blob store.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use localwayback_app::AppState;
use localwayback_core::config::{Config, DatabaseConfig};
use localwayback_core::db;
use localwayback_core::domain::Origin;
use localwayback_ia::repo::{self, NewCapture};
use localwayback_ingest::{IngestRequest, IngestService};
use localwayback_storage::StorageRouter;
use localwayback_ui::content;
use tower::ServiceExt;

const API: &str = "/web";

fn attach_origin(mut request: Request<Body>) -> Request<Body> {
    content::attach_replay_origin(&mut request);
    request
}

async fn state() -> Arc<AppState> {
    state_with(|_| {}, false).await
}

async fn state_with(mutate: impl FnOnce(&mut Config), auth_enabled: bool) -> Arc<AppState> {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config {
        database: DatabaseConfig {
            url: format!("sqlite://{}", dir.path().join("web.db").display()),
            max_connections: 2,
        },
        ..Config::default()
    };
    config.storage.data_dir = dir.path().join("data");
    config.storage.tiers[0].root = Some(dir.path().join("hot"));
    mutate(&mut config);
    std::fs::create_dir_all(&config.storage.data_dir).expect("data");
    let pool = db::connect(&config.database).await.expect("connect");
    db::migrate(&pool).await.expect("migrate");
    let router = Arc::new(
        StorageRouter::new(&config.storage, pool.clone(), None)
            .await
            .expect("router"),
    );
    let ingest = IngestService::new(
        pool.clone(),
        router.clone(),
        &config.storage.data_dir,
        config.uploads.clone(),
    )
    .expect("ingest");
    let state = AppState::new(
        pool,
        router,
        ingest,
        Arc::new(config),
        dir.path().join("data"),
        auth_enabled,
        None,
        None,
    );
    // Keep the temp dir alive for the process; the SQLite handles stay valid.
    std::mem::forget(dir);
    state
}

async fn insert_capture(
    state: &Arc<AppState>,
    timestamp: &str,
    url: &str,
    payload: Option<(&[u8], &str)>,
) -> String {
    let mut capture = NewCapture::new(
        url.to_string(),
        timestamp.to_string(),
        "ia_cdx",
        "ia_wayback",
    );
    capture.status = Some(200);
    capture.mime = Some(payload.map_or("text/html", |(_, mime)| mime).to_string());
    capture.digest = Some(format!("sha1:{timestamp}"));
    let (id, _) = repo::insert_capture(&state.pool, &capture)
        .await
        .expect("insert");
    let Some((bytes, mime)) = payload else {
        return id;
    };
    let directory = state.data_dir.join("tmp");
    std::fs::create_dir_all(&directory).expect("tmp");
    let path = directory.join(format!("payload-{timestamp}.bin"));
    std::fs::write(&path, bytes).expect("payload");
    let request = IngestRequest {
        filename: format!("payload-{timestamp}.bin"),
        claimed_mime: Some(mime.to_string()),
        title: Some(url.to_string()),
        collection_id: None,
        tags: Vec::new(),
        origin: Origin::IaWayback.as_str().to_string(),
        source_type: "ia_wayback".to_string(),
        source_ref: Some(format!("test:{timestamp}")),
        source_path: None,
        placement_key: None,
        size_hint: Some(bytes.len() as u64),
        pinned: false,
        actor: "test".to_string(),
        provenance_json: None,
    };
    let outcome = state
        .ingest
        .ingest_path(&path, request)
        .await
        .expect("ingest");
    repo::set_payload(
        &state.pool,
        &id,
        &outcome.blob_hash,
        outcome.size_bytes,
        Some(mime),
    )
    .await
    .expect("payload row");
    let _ = std::fs::remove_file(path);
    id
}

async fn request(router: axum::Router, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = router.oneshot(req).await.expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
        .await
        .expect("body")
        .to_vec();
    (status, headers, bytes)
}

async fn body(router: axum::Router, uri: &str) -> (StatusCode, String) {
    let (status, _, bytes) = request(
        router,
        Request::get(uri).body(Body::empty()).expect("request"),
    )
    .await;
    (status, String::from_utf8_lossy(&bytes).to_string())
}

fn html_capture() -> &'static [u8] {
    b"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
      Set-Cookie: tracking=yes; Path=/\r\nX-Powered-By: test\r\n\r\n\
      <html><head><base href=\"/assets/\"></head><body>\
      <a href=\"next.html?x=1&amp;y=2\">next</a>\
      <img src=\"/i.png\" srcset=\"a.png 1x, b.png 2x\">\
      <a href=\"mailto:archivist@example.com\">mail</a>\
      </body></html>"
}

#[tokio::test]
async fn web_screens_read_real_captures() {
    let state = state().await;
    for timestamp in ["20000101000000", "20010101000000", "20020101000000"] {
        let mut capture = NewCapture::new(
            "http://example.com/page".to_string(),
            timestamp.to_string(),
            "ia_cdx",
            "ia_wayback",
        );
        capture.status = Some(200);
        capture.mime = Some("text/html".to_string());
        capture.digest = Some(format!("sha1:{timestamp}"));
        capture.payload_present = localwayback_core::db::DbBool(timestamp != "20020101000000");
        repo::insert_capture(&state.pool, &capture)
            .await
            .expect("insert");
    }

    let router = content::router_with_state(state.clone());
    let (status, html) = body(router.clone(), "/web?url=http%3A%2F%2Fexample.com%2Fpage").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("3 total"), "timeline count missing: {html}");
    assert!(html.contains("2000-01-01 00:00:00"), "capture rows missing");
    assert!(html.contains("Nearest capture"), "nearest panel missing");
    assert!(html.contains("2002-01-01 00:00:00"));
    assert!(
        html.contains("data-href=\"/web/20000101000000/http://example.com/page\""),
        "capture rows should open the replay when clicked: {html}"
    );

    let (status, html) = body(router.clone(), "/web/timemap/example.com%2Fpage").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("3 capture(s)"), "timemap count missing");
}

#[tokio::test]
async fn replay_refuses_to_serve_an_empty_304_capture() {
    let state = state().await;
    let mut capture = NewCapture::new(
        "http://example.com/page".to_string(),
        "20000101000000".to_string(),
        "live_crawl",
        "crawl",
    );
    capture.status = Some(304);
    capture.mime = Some("text/html".to_string());
    repo::insert_capture(&state.pool, &capture)
        .await
        .expect("insert");
    let router = content::router_with_state(state);
    let (status, _headers, bytes) = request(
        router,
        Request::get(format!("{API}/20000101000000/http://example.com/page"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let html = String::from_utf8_lossy(&bytes);
    assert!(html.contains("Payload not archived"), "{html}");
    assert!(html.contains("304 Not Modified"), "{html}");
    assert!(!html.contains("replay-mode"), "{html}");
}

#[tokio::test]
async fn replay_serves_html_in_a_sandboxed_frame() {
    let state = state().await;
    insert_capture(
        &state,
        "20000101000000",
        "http://example.com/page",
        Some((html_capture(), "text/html")),
    )
    .await;
    let router = content::router_with_state(state.clone());

    let (status, headers, bytes) = request(
        router.clone(),
        Request::get(format!("{API}/20000101000000/http://example.com/page"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    let outer = String::from_utf8_lossy(&bytes);
    assert_eq!(status, StatusCode::OK);
    assert!(outer.contains("replay-bar"), "banner missing: {outer}");
    assert!(
        outer.contains("class=\"replay-mode\""),
        "replay should fill the viewport: {outer}"
    );
    assert!(
        outer.contains("captured by the Internet Archive"),
        "origin banner missing: {outer}"
    );
    assert!(
        outer.contains("sandbox=\"allow-forms allow-same-origin allow-popups\""),
        "iframe sandbox missing: {outer}"
    );
    let outer_csp = headers
        .get("content-security-policy")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    assert!(
        outer_csp.contains("style-src 'self'") && !outer_csp.contains("'unsafe-inline'"),
        "app chrome keeps its strict CSP: {outer_csp}"
    );
    assert!(
        outer.contains("/web/20000101000000if_/http://example.com/page"),
        "frame href missing: {outer}"
    );
    assert!(
        headers.get("set-cookie").is_none(),
        "the archived cookie must not be replayed"
    );
    assert!(headers.get("memento-datetime").is_some());

    let (status, headers, bytes) = request(
        router.clone(),
        Request::get(format!("{API}/20000101000000if_/http://example.com/page"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    let inner = String::from_utf8_lossy(&bytes);
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers
            .get("content-security-policy")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("sandbox")
                && value.contains("style-src 'self' 'unsafe-inline'")
                && value.contains("default-src 'none'")),
        "inner replay must allow archived CSS but block scripts"
    );
    assert!(headers.get("set-cookie").is_none());
    assert!(
        inner.contains("/web/20000101000000/http://example.com/assets/next.html"),
        "base-relative link was not rewritten: {inner}"
    );
    assert!(
        inner.contains("/web/20000101000000/http://example.com/i.png"),
        "root-relative image was not rewritten: {inner}"
    );
    assert!(
        inner.contains("mailto:archivist@example.com"),
        "mailto must be preserved: {inner}"
    );

    let (status, _, bytes) = request(
        router,
        Request::get(format!("{API}/20000101000000id_/http://example.com/page"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    let raw = String::from_utf8_lossy(&bytes);
    assert_eq!(status, StatusCode::OK);
    assert!(
        raw.contains("href=\"next.html?x=1&amp;y=2\""),
        "raw mode must not rewrite: {raw}"
    );
}

#[tokio::test]
async fn non_html_payloads_are_served_byte_for_byte() {
    let state = state().await;
    let png = b"\x89PNG\r\n\x1a\nnot-really-a-png";
    insert_capture(
        &state,
        "20000101000000",
        "http://example.com/logo.png",
        Some((png, "image/png")),
    )
    .await;
    let router = content::router_with_state(state.clone());
    let (status, headers, bytes) = request(
        router,
        Request::get(format!("{API}/20000101000000/http://example.com/logo.png"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("image/png")
    );
    assert_eq!(bytes, png);
}

#[tokio::test]
async fn missing_payloads_are_an_honest_404() {
    let state = state().await;
    insert_capture(&state, "20000101000000", "http://example.com/gone", None).await;
    let router = content::router_with_state(state.clone());
    let (status, _, bytes) = request(
        router,
        Request::get(format!("{API}/20000101000000/http://example.com/gone"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    let page = String::from_utf8_lossy(&bytes);
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(page.contains("Payload not archived"), "{page}");
    assert!(page.contains("offline"), "{page}");
    assert!(!page.contains("x-archive-passthrough"), "{page}");
}

#[tokio::test]
async fn nearest_capture_after_the_request_is_flagged() {
    let state = state().await;
    insert_capture(
        &state,
        "20010101000000",
        "http://example.com/page",
        Some((html_capture(), "text/html")),
    )
    .await;
    let router = content::router_with_state(state.clone());
    let (status, headers, bytes) = request(
        router,
        Request::get(format!("{API}/20000101000000/http://example.com/page"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get("x-archive-nearest")
            .and_then(|value| value.to_str().ok()),
        Some("20010101000000")
    );
    assert!(
        String::from_utf8_lossy(&bytes).contains("nearest capture after"),
        "the banner must say the capture is a later fallback"
    );
}

#[tokio::test]
async fn timegate_and_timemap_negotiate_memento() {
    let state = state().await;
    insert_capture(
        &state,
        "20000101000000",
        "http://example.com/page",
        Some((html_capture(), "text/html")),
    )
    .await;
    insert_capture(
        &state,
        "20010101000000",
        "http://example.com/page",
        Some((html_capture(), "text/html")),
    )
    .await;
    let router = content::router_with_state(state.clone());

    let (status, headers, _) = request(
        router.clone(),
        Request::get(format!("{API}/timegate/http://example.com/page"))
            .header("accept-datetime", "Sat, 01 Jul 2000 00:00:00 GMT")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(
        headers
            .get("location")
            .and_then(|value| value.to_str().ok()),
        Some("/web/20000101000000/http://example.com/page")
    );
    assert!(headers.get("memento-datetime").is_some());

    let (status, headers, bytes) = request(
        router,
        Request::get(format!("{API}/timemap/http://example.com/page"))
            .header("accept", "application/link-format")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    let timemap = String::from_utf8_lossy(&bytes);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("application/link-format; charset=utf-8")
    );
    assert!(timemap.contains("rel=\"memento\""), "{timemap}");
    assert!(timemap.contains("rel=\"original\""));
    assert_eq!(timemap.matches("rel=\"memento\"").count(), 2);
}

#[tokio::test]
async fn crafted_urls_never_reach_response_headers() {
    let state = state().await;
    let router = content::router_with_state(state);
    let (status, headers, _) = request(
        router,
        Request::get(format!(
            "{API}/20000101000000/http://example.com/%0d%0aX-Evil:%201"
        ))
        .body(Body::empty())
        .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(headers.get("x-evil").is_none());
}

#[tokio::test]
async fn captured_redirects_are_rewritten_in_the_same_mode() {
    let state = state().await;
    insert_capture(
        &state,
        "20000101000000",
        "http://example.com/dir/old",
        Some((
            b"HTTP/1.1 302 Found\r\nContent-Type: text/html\r\nLocation: /next?x=1\r\n\r\n<html>moved</html>",
            "text/html",
        )),
    )
    .await;
    let router = content::router_with_state(state);

    let (status, headers, _) = request(
        router.clone(),
        Request::get(format!("{API}/20000101000000/http://example.com/dir/old"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(
        headers
            .get("location")
            .and_then(|value| value.to_str().ok()),
        Some("/web/20000101000000/http://example.com/next%3Fx=1")
    );

    let (status, headers, _) = request(
        router.clone(),
        Request::get(format!(
            "{API}/20000101000000if_/http://example.com/dir/old"
        ))
        .body(Body::empty())
        .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(
        headers
            .get("location")
            .and_then(|value| value.to_str().ok()),
        Some("/web/20000101000000if_/http://example.com/next%3Fx=1")
    );

    let (status, headers, _) = request(
        router,
        Request::get(format!(
            "{API}/20000101000000id_/http://example.com/dir/old"
        ))
        .body(Body::empty())
        .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(
        headers
            .get("location")
            .and_then(|value| value.to_str().ok()),
        Some("/web/20000101000000id_/http://example.com/next%3Fx=1")
    );
}

#[tokio::test]
async fn replay_decodes_legacy_charsets_and_serves_utf8() {
    let state = state().await;
    insert_capture(
        &state,
        "20000101000000",
        "http://example.com/cafe",
        Some((
            b"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=windows-1252\r\n\r\n\
              <html><body>caf\xe9</body></html>",
            "text/html",
        )),
    )
    .await;
    let router = content::router_with_state(state.clone());

    let (status, headers, bytes) = request(
        router.clone(),
        Request::get(format!("{API}/20000101000000if_/http://example.com/cafe"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("text/html; charset=utf-8")
    );
    let body = std::str::from_utf8(&bytes).expect("valid utf-8");
    assert!(body.contains("café"), "{body}");

    insert_capture(
        &state,
        "20010101000000",
        "http://example.com/style.css",
        Some((
            b"HTTP/1.1 200 OK\r\nContent-Type: text/css; charset=iso-8859-1\r\n\r\n\
              body::after{content:'caf\xe9'}",
            "text/css",
        )),
    )
    .await;
    let (status, headers, bytes) = request(
        router,
        Request::get(format!(
            "{API}/20010101000000if_/http://example.com/style.css"
        ))
        .body(Body::empty())
        .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("text/css; charset=utf-8")
    );
    let body = std::str::from_utf8(&bytes).expect("valid utf-8");
    assert!(body.contains("café"), "{body}");
}

#[tokio::test]
async fn iframe_navigation_serves_inner_mode_without_the_banner() {
    let state = state().await;
    insert_capture(
        &state,
        "20000101000000",
        "http://example.com/page",
        Some((html_capture(), "text/html")),
    )
    .await;
    let router = content::router_with_state(state);

    let (status, headers, bytes) = request(
        router,
        Request::get(format!("{API}/20000101000000/http://example.com/page"))
            .header("sec-fetch-dest", "iframe")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let inner = String::from_utf8_lossy(&bytes);
    assert!(!inner.contains("replay-bar"), "banner nested: {inner}");
    assert!(
        inner.contains("/web/20000101000000/http://example.com/assets/next.html"),
        "inner rewriting missing: {inner}"
    );
    assert!(
        headers
            .get("content-security-policy")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("sandbox") && value.contains("default-src 'none'")),
        "iframe destination must keep the sandboxed inner CSP"
    );
}

#[tokio::test]
async fn lazy_attributes_and_plain_web_paths_are_rewritten() {
    let state = state().await;
    insert_capture(
        &state,
        "20000101000000",
        "http://example.com/page",
        Some((
            b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n\
              <html><head></head><body><img data-lazy-src=\"/lazy.png\" \
              data-lazy-srcset=\"a.png 1x, b.png 2x\">\
              <object data=\"/movie.swf\"></object>\
              <a href=\"/web/app.js\">plain web path</a></body></html>",
            "text/html",
        )),
    )
    .await;
    let router = content::router_with_state(state);
    let (status, _, bytes) = request(
        router,
        Request::get(format!("{API}/20000101000000if_/http://example.com/page"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let inner = String::from_utf8_lossy(&bytes);
    assert!(
        inner.contains("data-lazy-src=\"/web/20000101000000/http://example.com/lazy.png\""),
        "{inner}"
    );
    assert!(
        inner.contains("data-lazy-srcset=\"/web/20000101000000/http://example.com/a.png 1x"),
        "{inner}"
    );
    assert!(
        inner.contains("<object data=\"/web/20000101000000/http://example.com/movie.swf\""),
        "{inner}"
    );
    assert!(
        inner.contains("href=\"/web/20000101000000/http://example.com/web/app.js\""),
        "{inner}"
    );
}

fn replay_html_capture() -> &'static [u8] {
    b"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\r\n\
      <html><head><title>Hi</title></head><body>\
      <a href=\"/next\">next</a><img src=\"/i.png\">\
      <script>window.ran = 1;</script></body></html>"
}

#[tokio::test]
async fn configured_replay_origin_runs_scripts_and_injects_the_shim() {
    let state = state_with(
        |config| {
            config.wayback.replay_bind = "127.0.0.1:18421".to_string();
            config.wayback.replay_base_url = "http://localhost:18421".to_string();
        },
        false,
    )
    .await;
    insert_capture(
        &state,
        "20000101000000",
        "http://example.com/page",
        Some((replay_html_capture(), "text/html")),
    )
    .await;
    let ui = content::router_with_state(state.clone());

    let (status, headers, bytes) = request(
        ui,
        Request::get(format!("{API}/20000101000000/http://example.com/page"))
            .header("host", "127.0.0.1:8420")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let outer = String::from_utf8_lossy(&bytes);
    assert!(
        outer.contains(
            "src=\"http://localhost:18421/web/20000101000000if_/http://example.com/page\""
        ),
        "iframe must load the replay origin: {outer}"
    );
    assert!(
        outer.contains("sandbox=\"allow-scripts allow-same-origin allow-forms\""),
        "configured iframe allows scripts without popups: {outer}"
    );
    assert!(
        !outer.contains("allow-top-navigation") && !outer.contains("allow-popups"),
        "top navigation and popups must stay blocked: {outer}"
    );
    let csp = headers
        .get("content-security-policy")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    assert!(
        csp.contains("frame-src http://localhost:18421"),
        "UI CSP must allow the replay frame origin: {csp}"
    );

    let replay = content::replay_router(state.clone()).fallback(content::replay_fallback);
    let inner_request = attach_origin(
        Request::get(format!("{API}/20000101000000if_/http://example.com/page"))
            .body(Body::empty())
            .expect("request"),
    );
    let (status, headers, bytes) = request(replay.clone(), inner_request).await;
    assert_eq!(status, StatusCode::OK);
    let inner = String::from_utf8_lossy(&bytes);
    assert!(
        inner.contains("window.__LW={\"origin\":\"http://example.com\",\"prefix\":\"/web/\",\"ts\":\"20000101000000\"}"),
        "window.__LW config missing: {inner}"
    );
    assert!(
        inner.contains("<script src=\"/__lw/replay.js\"></script>"),
        "shim script missing: {inner}"
    );
    assert!(
        inner.find("window.__LW").unwrap() < inner.find("<title>").unwrap(),
        "shim must be injected first in <head>: {inner}"
    );
    assert!(
        inner.contains("<script>window.ran = 1;</script>"),
        "rewriter keeps archived scripts in replay-origin mode: {inner}"
    );
    let inner_csp = headers
        .get("content-security-policy")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    assert!(
        inner_csp.contains("script-src 'self' 'unsafe-inline' 'unsafe-eval'")
            && inner_csp.contains("frame-ancestors http://127.0.0.1:8420 'self'")
            && inner_csp.contains("connect-src 'self'")
            && inner_csp.contains("sandbox allow-scripts allow-same-origin allow-forms")
            && inner_csp.contains("base-uri 'self'")
            && inner_csp.contains("worker-src 'none'")
            && !inner_csp.contains("allow-popups"),
        "replay-origin CSP mismatch: {inner_csp}"
    );

    let (status, headers, bytes) = request(
        replay.clone(),
        attach_origin(
            Request::get("/__lw/replay.js")
                .body(Body::empty())
                .expect("request"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("application/javascript")),
        "shim content type"
    );
    let shim = String::from_utf8_lossy(&bytes);
    assert!(shim.contains("window.__LW") && shim.contains("XMLHttpRequest"));

    let (status, headers, _) = request(
        replay,
        attach_origin(
            Request::get("/api/data.json?x=1")
                .header(
                    "referer",
                    "http://localhost:18421/web/20000101000000if_/http://example.com/page",
                )
                .body(Body::empty())
                .expect("request"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        headers
            .get("location")
            .and_then(|value| value.to_str().ok()),
        Some("/web/20000101000000if_/http://example.com/api/data.json%3Fx=1")
    );
}

#[tokio::test]
async fn configured_replay_origin_mints_and_checks_tokens_when_auth_is_on() {
    let state = state_with(
        |config| {
            config.wayback.replay_bind = "127.0.0.1:18421".to_string();
            config.wayback.replay_base_url = "http://localhost:18421".to_string();
        },
        true,
    )
    .await;
    insert_capture(
        &state,
        "20000101000000",
        "http://example.com/page",
        Some((replay_html_capture(), "text/html")),
    )
    .await;
    let ui = content::router_with_state(state.clone());
    let (status, _, bytes) = request(
        ui,
        Request::get(format!("{API}/20000101000000/http://example.com/page"))
            .header("host", "127.0.0.1:8420")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let outer = String::from_utf8_lossy(&bytes);
    let marker = "src=\"http://localhost:18421/r/";
    let start = outer.find(marker).expect("tokenized iframe src") + marker.len();
    let rest = &outer[start..];
    let end = rest.find('/').expect("token end");
    let token = &rest[..end];
    assert!(!token.is_empty(), "{outer}");
    assert!(
        rest[end..].starts_with("/20000101000000if_/http://example.com/page\""),
        "unexpected replay URL: {outer}"
    );

    let replay = content::replay_router(state.clone());
    let token_url = format!("/r/{token}/20000101000000if_/http://example.com/page");
    let (status, headers, bytes) = request(
        replay.clone(),
        attach_origin(
            Request::get(&token_url)
                .body(Body::empty())
                .expect("request"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let inner = String::from_utf8_lossy(&bytes);
    let prefix_marker = "\"prefix\":\"/r/";
    let prefix_start = inner
        .find(prefix_marker)
        .expect("shim prefix mismatch")
        + "\"prefix\":\"".len();
    let prefix_end = inner[prefix_start..].find('"').expect("prefix end") + prefix_start;
    let inner_prefix = &inner[prefix_start..prefix_end];
    assert!(
        inner_prefix.ends_with('/')
            && inner.contains(&format!(
                "src=\"{inner_prefix}20000101000000/http://example.com/i.png\""
            )),
        "rewriter must emit token-prefixed URLs: {inner}"
    );
    let expected_lw = format!(
        "{{\"origin\":\"http://example.com\",\"prefix\":\"{inner_prefix}\",\"ts\":\"20000101000000\"}}"
    );
    assert!(
        inner.contains(&expected_lw),
        "shim prefix must carry the token: {inner}"
    );

    let wrong_host_url = format!("/r/{token}/20000101000000if_/http://other.example/page");
    let (status, _, _) = request(
        replay.clone(),
        attach_origin(
            Request::get(&wrong_host_url)
                .body(Body::empty())
                .expect("request"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "wrong-host token must be rejected");
    assert!(
        headers
            .get("content-security-policy")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("frame-ancestors http://127.0.0.1:8420"))
    );

    let bad_url = format!("/r/{token}x/20000101000000if_/http://example.com/page");
    let (status, _, _) = request(
        replay.clone(),
        attach_origin(Request::get(&bad_url).body(Body::empty()).expect("request")),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _, _) = request(
        replay,
        attach_origin(
            Request::get(format!("{API}/20000101000000if_/http://example.com/page"))
                .body(Body::empty())
                .expect("request"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn ui_router_never_exposes_replay_origin_routes() {
    for configured in [false, true] {
        let state = if configured {
            state_with(
                |config| {
                    config.wayback.replay_bind = "127.0.0.1:18421".to_string();
                    config.wayback.replay_base_url = "http://localhost:18421".to_string();
                },
                false,
            )
            .await
        } else {
            state().await
        };
        let ui = content::router_with_state(state);
        for uri in [
            "/r/token/20000101000000if_/http://example.com/page",
            "/__lw/replay.js",
        ] {
            let (status, _, _) = request(
                ui.clone(),
                Request::get(uri).body(Body::empty()).expect("request"),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "{uri} configured={configured}"
            );
        }
    }
}

#[tokio::test]
async fn same_host_request_falls_back_to_unscripted_iframe() {
    let state = state_with(
        |config| {
            config.wayback.replay_bind = "127.0.0.1:18421".to_string();
            config.wayback.replay_base_url = "http://localhost:18421".to_string();
        },
        false,
    )
    .await;
    insert_capture(
        &state,
        "20000101000000",
        "http://example.com/page",
        Some((replay_html_capture(), "text/html")),
    )
    .await;
    let ui = content::router_with_state(state);
    let (status, headers, bytes) = request(
        ui,
        Request::get(format!("{API}/20000101000000/http://example.com/page"))
            .header("host", "localhost:18421")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let outer = String::from_utf8_lossy(&bytes);
    assert!(
        outer.contains("sandbox=\"allow-forms allow-same-origin allow-popups\""),
        "fallback must block scripts: {outer}"
    );
    assert!(
        outer.contains("src=\"/web/20000101000000if_/http://example.com/page\""),
        "fallback iframe must stay on the UI origin: {outer}"
    );
    let csp = headers
        .get("content-security-policy")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    assert!(
        !csp.contains("frame-src http://localhost:18421"),
        "unscripted fallback must not allow the replay origin frame: {csp}"
    );
}

#[tokio::test]
async fn replay_token_rewrites_with_requested_timestamp_across_nearest_captures() {
    let state = state_with(
        |config| {
            config.wayback.replay_bind = "127.0.0.1:18421".to_string();
            config.wayback.replay_base_url = "http://localhost:18421".to_string();
        },
        true,
    )
    .await;
    insert_capture(
        &state,
        "20000101000000",
        "http://example.com/page",
        Some((replay_html_capture(), "text/html")),
    )
    .await;
    insert_capture(
        &state,
        "20010101000000",
        "http://example.com/style.css",
        Some((
            b"HTTP/1.1 200 OK\r\nContent-Type: text/css\r\n\r\n\
              body { background: url(bg.png); }",
            "text/css",
        )),
    )
    .await;
    let ui = content::router_with_state(state.clone());
    let (status, _, bytes) = request(
        ui,
        Request::get(format!("{API}/20000101000000/http://example.com/page"))
            .header("host", "127.0.0.1:8420")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let outer = String::from_utf8_lossy(&bytes);
    let marker = "src=\"http://localhost:18421/r/";
    let start = outer.find(marker).expect("tokenized iframe src") + marker.len();
    let rest = &outer[start..];
    let end = rest.find('/').expect("token end");
    let token = &rest[..end];

    let replay = content::replay_router(state.clone());
    let css_url = format!("/r/{token}/20000101000000if_/http://example.com/style.css");
    let (status, _, bytes) = request(
        replay.clone(),
        attach_origin(Request::get(&css_url).body(Body::empty()).expect("request")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let css = String::from_utf8_lossy(&bytes);
    assert!(
        css.contains("/r/")
            && css.contains("/20000101000000/http://example.com/bg.png"),
        "CSS must rewrite with the token timestamp, not the nearest capture: {css}"
    );
    assert!(!css.contains("20010101000000"), "{css}");

    // The token route and shim are not reachable without the replay-origin marker.
    let (status, _, _) = request(
        replay.clone(),
        Request::get(format!(
            "/r/{token}/20000101000000if_/http://example.com/page"
        ))
        .body(Body::empty())
        .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = request(
        replay,
        Request::get("/__lw/replay.js")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn replay_token_rewrites_cross_host_resources_with_their_own_token() {
    let state = state_with(
        |config| {
            config.wayback.replay_bind = "127.0.0.1:18421".to_string();
            config.wayback.replay_base_url = "http://localhost:18421".to_string();
        },
        true,
    )
    .await;
    insert_capture(
        &state,
        "20000101000000",
        "http://example.com/page",
        Some((
            b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n\
              <html><head></head><body><img src=\"https://cdn.example.net/x.png\"></body></html>",
            "text/html",
        )),
    )
    .await;
    insert_capture(
        &state,
        "20000101000000",
        "https://cdn.example.net/x.png",
        Some((
            b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\n\r\nPNGDATA",
            "image/png",
        )),
    )
    .await;
    let ui = content::router_with_state(state.clone());
    let (_, _, outer) = request(
        ui,
        Request::get(format!("{API}/20000101000000/http://example.com/page"))
            .header("host", "127.0.0.1:8420")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    let outer = String::from_utf8_lossy(&outer);
    let marker = "src=\"http://localhost:18421/r/";
    let start = outer.find(marker).expect("tokenized iframe src") + marker.len();
    let rest = &outer[start..];
    let page_token = &rest[..rest.find('/').expect("token end")];

    let replay = content::replay_router(state.clone());
    let iframe_url = format!("/r/{page_token}/20000101000000if_/http://example.com/page");
    let (status, _, inner) = request(
        replay.clone(),
        attach_origin(
            Request::get(&iframe_url)
                .body(Body::empty())
                .expect("request"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let inner = String::from_utf8_lossy(&inner);
    let src_start = inner.find("src=\"/r/").expect("tokenized img src") + "src=\"".len();
    let src_end = inner[src_start..].find('"').expect("src end") + src_start;
    let img_url = &inner[src_start..src_end];
    assert!(
        img_url.ends_with("/20000101000000/https://cdn.example.net/x.png"),
        "{inner}"
    );
    let cdn_token = img_url
        .strip_prefix("/r/")
        .and_then(|rest| rest.split_once('/').map(|(token, _)| token))
        .expect("cdn token");
    assert_ne!(page_token, cdn_token, "per-host token required: {inner}");

    let (status, _, bytes) = request(
        replay.clone(),
        attach_origin(Request::get(img_url).body(Body::empty()).expect("request")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "cdn token must verify");
    assert_eq!(bytes, b"PNGDATA");

    let wrong_token_url = img_url.replacen(cdn_token, page_token, 1);
    let (status, _, _) = request(
        replay,
        attach_origin(
            Request::get(&wrong_token_url)
                .body(Body::empty())
                .expect("request"),
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "page token must not work for another archived host"
    );
}

#[tokio::test]
async fn scripted_iframe_requires_matching_ui_host_or_uri_authority() {
    let state = state_with(
        |config| {
            config.wayback.replay_bind = "127.0.0.1:18421".to_string();
            config.wayback.replay_base_url = "http://localhost:18421".to_string();
        },
        false,
    )
    .await;
    insert_capture(
        &state,
        "20000101000000",
        "http://example.com/page",
        Some((replay_html_capture(), "text/html")),
    )
    .await;
    let ui = content::router_with_state(state);

    // No Host header: use the absolute request URI authority (HTTP/2 style).
    let (status, _, bytes) = request(
        ui.clone(),
        Request::builder()
            .method("GET")
            .uri("http://127.0.0.1:8420/web/20000101000000/http://example.com/page")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let outer = String::from_utf8_lossy(&bytes);
    assert!(
        outer.contains(
            "src=\"http://localhost:18421/web/20000101000000if_/http://example.com/page\""
        ),
        "HTTP/2 authority should enable scripted replay: {outer}"
    );

    // A foreign Host is neither the UI host nor the replay host: unscripted.
    let (status, _, bytes) = request(
        ui,
        Request::get(format!("{API}/20000101000000/http://example.com/page"))
            .header("host", "evil.example:8420")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let outer = String::from_utf8_lossy(&bytes);
    assert!(
        outer.contains("sandbox=\"allow-forms allow-same-origin allow-popups\""),
        "foreign Host must fall back to unscripted: {outer}"
    );
}
