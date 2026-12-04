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
        let env = test_env().await;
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

const ROUTES: &[&str] = &["/git", "/ingest"];

#[tokio::test]
async fn every_route_renders_with_chrome() {
    for path in ROUTES {
        let (status, html, headers) = get(path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(!html.is_empty(), "{path}: empty body");
        assert_chrome(&html, path);
        assert_no_inline_script(&html, path);
        assert_eq!(
            headers.get(header::CONTENT_SECURITY_POLICY).unwrap(),
            "default-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; frame-ancestors 'self'",
            "{path}: CSP"
        );
        assert_links_resolve(&html, path).await;
    }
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
