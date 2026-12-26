//! Render every content route through tower's `oneshot` and check the shared
//! invariants: 200, chrome, theme, skip link, escaping, CSP and link targets.

use std::sync::Arc;

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use http_body_util::BodyExt;
use localwayback_app::AppState;
use localwayback_ingest::IngestService;
use localwayback_testing::test_env;
use localwayback_ui::content::router_with_state;
use tower::ServiceExt;

static APP: tokio::sync::OnceCell<(tempfile::TempDir, Arc<AppState>)> =
    tokio::sync::OnceCell::const_new();

async fn app() -> Arc<AppState> {
    APP.get_or_init(|| async {
        let mut env = test_env().await;
        // Keep the multipart fallback tests small; the production default is
        // `uploads.max_direct_bytes`.
        env.config.uploads.max_direct_bytes = 64 * 1024;
        let ingest = IngestService::new(
            env.pool.clone(),
            env.router.clone(),
            &env.config.storage.data_dir,
            env.config.uploads.clone(),
        )
        .expect("ingest");
        let state = AppState::new(
            env.pool.clone(),
            env.router.clone(),
            ingest,
            Arc::new(env.config.clone()),
            env.config.storage.data_dir.clone(),
            false,
            None,
            None,
        );
        (env.dir, state)
    })
    .await
    .1
    .clone()
}

async fn get(path: &str) -> (StatusCode, String, axum::http::HeaderMap) {
    let res = router_with_state(app().await)
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(body.to_vec()).unwrap(), headers)
}

async fn post_multipart(
    path: &str,
    fields: &[(&str, Option<&str>, &[u8])],
) -> (StatusCode, String, axum::http::HeaderMap) {
    let boundary = "lw-test-boundary";
    let mut body = Vec::new();
    for (name, filename, bytes) in fields {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        match filename {
            Some(filename) => body.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\n\
                     Content-Type: application/octet-stream\r\n\r\n"
                )
                .as_bytes(),
            ),
            None => body.extend_from_slice(
                format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
            ),
        }
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    let res = router_with_state(app().await)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(body.to_vec()).unwrap(), headers)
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

fn assert_no_fixture_markers(html: &str, path: &str) {
    for marker in [
        "gratefuldead1977-05-08",
        "nightowl-bbs-1997",
        "e771…41fe",
        "18.4 GiB",
        "412 new",
    ] {
        assert!(
            !html.contains(marker),
            "{path}: fixture marker {marker:?} leaked into the page"
        );
    }
}

fn assert_chrome(html: &str, path: &str) {
    assert!(
        html.starts_with("<!doctype html>"),
        "{path}: missing doctype"
    );
    assert!(
        html.contains("<html lang=\"en\" data-theme=\"light\">"),
        "{path}: missing data-theme"
    );
    assert!(
        html.contains("class=\"skip\" href=\"#main\""),
        "{path}: missing skip link"
    );
    assert!(html.contains("<main id=\"main\""), "{path}: missing main");
    assert!(
        html.contains("class=\"site-head\""),
        "{path}: missing header"
    );
    assert!(
        html.contains("class=\"foot-site\""),
        "{path}: missing footer"
    );
    assert!(
        html.contains("/static/theme.js"),
        "{path}: theme boot missing"
    );
    assert!(
        !html.contains(" style=\""),
        "{path}: inline style attribute"
    );
    assert!(
        !html.contains("<script>alert"),
        "{path}: unescaped fixture script"
    );
}

fn assert_no_inline_script(html: &str, path: &str) {
    // The only scripts are external: /static/theme.js and /static/app.js.
    let mut rest = html;
    while let Some(idx) = rest.find("<script") {
        let tail = &rest[idx..];
        assert!(
            tail.starts_with("<script src=\"/static/"),
            "{path}: inline script"
        );
        rest = &tail[1..];
    }
}

fn internal_targets(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(idx) = rest.find("href=\"") {
        let tail = &rest[idx + 6..];
        if let Some(end) = tail.find('"') {
            let target = &tail[..end];
            if target.starts_with('/') && !target.starts_with("//") {
                out.push(target.to_owned());
            }
            rest = &tail[end..];
        } else {
            break;
        }
    }
    out
}

/// Paths served by other shards or by the core reader. The content router
/// cannot resolve them, so the link check only proves they are absolute.
fn is_other_shard(path: &str) -> bool {
    path == "/"
        || path == "/web/"
        || path == "/git/"
        || path == "/search"
        || path == "/admin"
        || path == "/admin/torrents"
        || path == "/preferences"
        || path == "/account"
        || path.starts_with("/items/")
        || path == "/web"
        || path.starts_with("/web/")
        || path.starts_with("/git/")
        || path == "/torrents"
        || path.starts_with("/torrents/")
        || path == "/export"
        || path.starts_with("/setup/")
        || path.starts_with("/tags/")
        || path.starts_with("/collections")
        || path.starts_with("/admin/")
        || path == "/jobs"
        || path == "/upload"
        || path.starts_with("/static/")
}

async fn assert_links_resolve(html: &str, path: &str) {
    for target in internal_targets(html) {
        if is_other_shard(&target) || target.starts_with("/static/") {
            continue;
        }
        let (status, _, _) = get(&target).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{path}: internal link {target} did not resolve"
        );
    }
}

const ROUTES: &[&str] = &[
    "/git",
    "/ingest",
    "/ingest?source=files",
    "/ingest?source=warc",
    "/ingest?source=ia",
];

#[tokio::test]
async fn every_route_renders_with_chrome() {
    for path in ROUTES {
        let (status, html, headers) = get(path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(!html.is_empty(), "{path}: empty body");
        assert_chrome(&html, path);
        assert_no_inline_script(&html, path);
        assert_no_fixture_markers(&html, path);
        assert_eq!(
            headers.get(header::CONTENT_SECURITY_POLICY).unwrap(),
            "default-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; frame-ancestors 'self'",
            "{path}: CSP"
        );
        assert_links_resolve(&html, path).await;
    }
}

#[tokio::test]
async fn ingest_page_has_source_tabs_and_one_form() {
    let (status, html, _) = get("/ingest").await;
    assert_eq!(status, StatusCode::OK);
    for href in [
        "/ingest?source=files",
        "/ingest?source=warc",
        "/ingest?source=ia",
    ] {
        assert!(html.contains(&format!("href=\"{href}\"")), "missing {href}");
    }
    assert!(
        !html.contains("/ingest/torrent") && !html.contains("source=torrent"),
        "a disabled torrent tab must not be advertised"
    );
    assert!(
        html.contains("action=\"/upload\""),
        "files tab embeds upload form"
    );
    assert!(html.contains("enctype=\"multipart/form-data\""));
    assert!(html.contains("localwayback import dir &lt;path&gt;"));
    assert!(!html.contains("Folder on disk</a>"));

    let (status, _, _) = get("/ingest?source=torrent").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn each_ingest_source_has_its_own_form() {
    let cases = [
        ("/ingest?source=ia", "action=\"/ingest/ia\""),
        ("/ingest?source=warc", "action=\"/ingest/warc\""),
    ];
    for (path, needle) in cases {
        let (status, html, _) = get(path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(html.contains(needle), "{path}: missing own form");
        assert!(html.contains("localwayback import dir &lt;path&gt;"));
    }

    let (status, html, _) = get("/ingest?source=warc").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains("enctype=\"multipart/form-data\""),
        "WARC form must be multipart"
    );
    assert!(
        html.contains("type=\"file\""),
        "WARC form needs a file input"
    );
}

#[tokio::test]
async fn old_ingest_urls_redirect_to_the_new_page() {
    for (path, target) in [
        ("/ingest/files", "/upload"),
        ("/ingest/folder", "/ingest?source=files"),
        ("/ingest/ia", "/ingest?source=ia"),
        ("/ingest/warc", "/ingest?source=warc"),
    ] {
        let (status, _, headers) = get(path).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{path}");
        assert_eq!(headers.get(header::LOCATION).unwrap(), target, "{path}");
    }
}

#[tokio::test]
async fn torrent_tab_is_hidden_when_torrents_are_disabled() {
    let (status, html, _) = get("/ingest").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!html.contains("/ingest/torrent"));
    assert!(!html.contains("source=torrent"));

    let (status, _, headers) = get("/ingest/torrent").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers.get(header::LOCATION).unwrap(),
        "/torrents/setup",
        "disabled torrents should send the operator to consent"
    );
}

#[tokio::test]
async fn warc_upload_rejects_a_non_warc_file() {
    let (status, html, _) = post_multipart(
        "/ingest/warc",
        &[("file", Some("notes.txt"), b"not a warc at all")],
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{html}");
    assert_chrome(&html, "/ingest/warc");
    assert!(html.contains("Import failed"));
    assert!(html.contains("not a .warc or .warc.gz"));

    let (status, html, _) = post_multipart(
        "/ingest/warc",
        &[("file", Some("broken.warc"), b"definitely not a record")],
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{html}");
    assert!(html.contains("does not start with a WARC"));
}

#[tokio::test]
async fn warc_upload_creates_an_item_and_indexes_records() {
    let state = app().await;
    let data = format!(
        "{}{}",
        warc_record("http://example.org/one", "first"),
        warc_record("http://example.org/two", "second")
    );
    let (status, html, _) = post_multipart(
        "/ingest/warc",
        &[
            ("file", Some("fixture.warc"), data.as_bytes()),
            ("tags", None, b"project:test"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert_chrome(&html, "/ingest/warc");
    assert!(html.contains("WARC imported"), "{html}");
    assert!(html.contains("fixture.warc"));
    assert!(html.contains("/items/"), "result should link the item");
    assert!(html.contains("project:test"));

    let items: i64 = localwayback_core::db::query_scalar("SELECT COUNT(*) FROM items")
        .fetch_one(&state.pool)
        .await
        .expect("count items");
    assert!(items >= 1, "the WARC should create an item");
    let captures: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM web_captures WHERE source_type = 'local_warc'",
    )
    .fetch_one(&state.pool)
    .await
    .expect("count captures");
    assert_eq!(captures, 2, "both response records should be indexed");
}

#[tokio::test]
async fn ingest_files_redirects_to_upload() {
    let (status, _, headers) = get("/ingest/files").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(headers.get(header::LOCATION).unwrap(), "/upload");
}

#[tokio::test]
async fn ingest_forms_offer_collection_dropdowns() {
    let state = app().await;
    localwayback_core::repos::collections::create(
        &state.pool,
        "zines",
        "Zines",
        None,
        None,
        "public",
    )
    .await
    .expect("collection");
    for (path, id) in [
        ("/ingest?source=warc", "collection"),
        ("/ingest?source=ia", "ia-collection"),
    ] {
        let res = router_with_state(state.clone())
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{path}");
        let body = res.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            html.contains(&format!(
                "<select class=\"select\" id=\"{id}\" name=\"collection\">"
            )),
            "{path}: missing collection select"
        );
        assert!(html.contains("<option value=\"zines\">Zines ("), "{path}");
    }
}

#[tokio::test]
async fn ia_enqueued_job_links_the_jobs_page_only_for_admins() {
    let state = app().await;
    let path = "/ingest?source=ia&enqueued=01JOBTEST";
    let res = router_with_state(state.clone())
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let html = String::from_utf8(body.to_vec()).unwrap();
    assert!(html.contains("Import started"), "{html}");
    assert!(
        !html.contains("/admin/jobs?job=01JOBTEST"),
        "non-admins must not get a jobs link: {html}"
    );

    let mut request = Request::builder().uri(path).body(Body::empty()).unwrap();
    request
        .extensions_mut()
        .insert(localwayback_auth::AuthPrincipal::anonymous(true));
    let res = router_with_state(state.clone())
        .oneshot(request)
        .await
        .unwrap();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let html = String::from_utf8(body.to_vec()).unwrap();
    assert!(
        html.contains("href=\"/admin/jobs?job=01JOBTEST\""),
        "{html}"
    );
}

#[tokio::test]
async fn theme_override_and_cookie() {
    let (_, html, _) = get("/ingest?theme=dark").await;
    assert!(html.contains("data-theme=\"dark\""));

    let res = router_with_state(app().await)
        .oneshot(
            Request::builder()
                .uri("/ingest")
                .header(header::COOKIE, "lw_theme=dark")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let html = String::from_utf8(body.to_vec()).unwrap();
    assert!(html.contains("data-theme=\"dark\""));
}

#[tokio::test]
async fn unknown_records_are_404_with_chrome() {
    for path in [
        "/git/github/nobody/nothing",
        "/git/github/nobody/nothing/issues/999",
        "/git/github/nobody/nothing/pulls/1",
        "/git/github/nobody/nothing/wiki/elsewhere",
    ] {
        let (status, html, _) = get(path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_chrome(&html, path);
        assert!(html.contains("Back to the archive"), "{path}: 404 body");
    }
}

#[test]
fn static_assets_are_embedded_and_css_matches_mockup() {
    let css =
        localwayback_ui::content::asset("design-system.css").expect("design-system.css embedded");
    let text = std::str::from_utf8(css.data.as_ref()).expect("css is utf-8");
    assert!(text.contains("--paper-0: #f4f1ea"), "light tokens present");
    assert!(text.contains("--paper-0: #171512"), "dark tokens present");
    assert!(
        text.contains("--o-torrent-fg"),
        "torrent origin tokens present"
    );
    assert!(text.len() > 20_000, "stylesheet looks truncated");
    let shard = localwayback_ui::content::asset("shard.css").expect("shard.css embedded");
    assert!(shard.data.windows(9).any(|w| w == b"meter-ctl"));
}
