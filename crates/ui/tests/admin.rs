//! Admin shard tests: every route renders with chrome, escaping works, the CSP
//! is safe and every internal link points at something real.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use localwayback_ui::admin::{router, static_router};
use tower::ServiceExt;

/// Routes this shard owns. `/admin/blobs/latest` is the alias the subnav uses;
/// any other blob hash is dynamic and checked separately.
const ROUTES: &[&str] = &[
    "/admin",
    "/admin/users",
    "/admin/audit",
    "/admin/backups",
    "/admin/config",
    "/admin/logs",
    "/admin/blobs/latest",
    "/admin/crawl",
    "/admin/integrity",
    "/admin/torrents",
    "/admin/takedowns",
    "/jobs",
    "/preferences",
];

/// Internal links that belong to sibling shards or the core router. They must
/// exist in the final app; the shard only needs to spell them consistently.
const CORE_HREFS: &[&str] = &[
    "/",
    "/web",
    "/web/",
    "/git/",
    "/torrents",
    "/ingest",
    "/search",
    "/static/design-system.css",
    "/static/shard.css",
];

fn app() -> Router {
    router().merge(static_router())
}

async fn get(uri: &str) -> (StatusCode, String, axum::http::HeaderMap) {
    let response = app()
        .oneshot(
            Request::builder()
                .uri(uri)
                .body(Body::empty())
                .expect("request builds"),
        )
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

#[tokio::test]
async fn every_admin_route_renders_with_chrome() {
    for route in ROUTES {
        let (status, body, headers) = get(route).await;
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
    for route in ROUTES {
        let (_, body, _) = get(route).await;
        assert!(
            !body.contains("style="),
            "{route} must not use a style attribute"
        );
        assert!(
            !body.contains("<script>"),
            "{route} must not contain an inline script"
        );
        assert!(
            body.contains("<script src=\"/static/theme.js\""),
            "{route} boots the theme from the external script"
        );
    }
}

#[tokio::test]
async fn fixture_script_tag_is_escaped() {
    let (status, body, _) = get("/admin/audit").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("&#60;script&#62;"),
        "fixture markup must be escaped"
    );
    assert!(
        !body.contains("<script>alert"),
        "fixture markup must never be injected as HTML"
    );
}

#[tokio::test]
async fn unknown_blob_hash_is_404_with_chrome() {
    let (status, body, _) = get("/admin/blobs/deadbeef").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("data-theme=\"light\""));
    assert!(body.contains("Skip to content"));
    assert!(body.contains("Not found"));
    assert!(body.contains("deadbeef"));
}

#[tokio::test]
async fn blob_prefix_resolves() {
    let (status, body, _) = get("/admin/blobs/9c02a1f4").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("9c02a1…7de7"));
}

#[tokio::test]
async fn theme_query_overrides_server_theme() {
    let (_, dark, _) = get("/admin?theme=dark").await;
    assert!(dark.contains("data-theme=\"dark\""));
    assert!(dark.contains("Switch to light theme"));

    let (_, light, _) = get("/admin?theme=light").await;
    assert!(light.contains("data-theme=\"light\""));
    assert!(light.contains("Switch to dark theme"));
}

#[tokio::test]
async fn preferences_offer_light_dark_system() {
    let (status, body, _) = get("/preferences").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("value=\"light\""));
    assert!(body.contains("value=\"dark\""));
    assert!(body.contains("value=\"system\""));
}

#[tokio::test]
async fn every_internal_href_is_routable() {
    for route in ROUTES {
        let (_, body, _) = get(route).await;
        for href in hrefs(&body) {
            if !href.starts_with('/') {
                continue;
            }
            let path = href.split(['?', '#']).next().unwrap_or(&href);
            let known = ROUTES.contains(&path)
                || CORE_HREFS.contains(&path)
                || path.starts_with("/admin/blobs/")
                || path.starts_with("/git/")
                || path.starts_with("/web/")
                || path.starts_with("/torrents/");
            assert!(known, "{route} links to unknown path {href}");
        }
    }
}

#[tokio::test]
async fn stylesheets_are_served_and_the_design_system_is_untouched() {
    let (status, body, headers) = get("/static/design-system.css").await;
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

    let (status, shard, _) = get("/static/shard.css").await;
    assert_eq!(status, StatusCode::OK);
    assert!(shard.contains(".meter-ctl"));
    assert!(
        !shard.contains('#') && !shard.contains("rgb("),
        "shard.css may only use design tokens"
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
