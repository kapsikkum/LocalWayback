//! Reader-route render tests: every route once through `oneshot`, plus the
//! escaping, theme, header and timing contracts.

use std::time::Instant;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use http_body_util::BodyExt;
use tower::ServiceExt;

const READER_ROUTES: &[&str] = &[
    "/",
    "/search",
    "/items/ia-gd1977-05-08",
    "/collections",
    "/collections/small-web",
    "/tags/year:1998",
    "/web",
    "/web/19981114114702/http%3A%2F%2Fwww.geocities.com%2FSiliconValley%2FLakes%2F3318%2F",
    "/web/timemap/http%3A%2F%2Fwww.geocities.com%2FSiliconValley%2FLakes%2F3318%2F",
];

async fn get_with(uri: &str, headers: HeaderMap) -> (StatusCode, HeaderMap, String) {
    let mut request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    *request.headers_mut() = headers;

    let response = localwayback_ui::app().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, headers, String::from_utf8(body.to_vec()).unwrap())
}

async fn get(uri: &str) -> (StatusCode, HeaderMap, String) {
    get_with(uri, HeaderMap::new()).await
}

#[tokio::test]
async fn every_reader_route_renders() {
    for route in READER_ROUTES {
        let (status, headers, body) = get(route).await;
        assert_eq!(status, StatusCode::OK, "{route}");
        assert!(!body.is_empty(), "{route}: empty body");
        assert!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.starts_with("text/html")),
            "{route}: content type"
        );
        assert!(body.contains("data-theme="), "{route}: missing data-theme");
        assert!(
            body.contains("class=\"skip\" href=\"#main\""),
            "{route}: skip link"
        );
        assert!(
            body.contains("<main id=\"main\" class=\"page\">"),
            "{route}: main"
        );
        assert!(
            !body.contains("<script>alert"),
            "{route}: unescaped fixture script"
        );
    }
}

#[tokio::test]
async fn healthz_is_plain_ok() {
    let (status, _, body) = get("/healthz").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "ok\n");
}

#[tokio::test]
async fn security_headers_on_every_response() {
    for route in ["/", "/nope", "/static/design-system.css", "/healthz"] {
        let (_, headers, _) = get(route).await;
        assert!(
            headers.get(header::CONTENT_SECURITY_POLICY).is_some(),
            "{route}: CSP"
        );
        assert_eq!(
            headers.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
            "nosniff"
        );
        assert_eq!(headers.get(header::REFERRER_POLICY).unwrap(), "same-origin");
    }
    let (_, headers, _) = get("/").await;
    let csp = headers
        .get(header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(csp.contains("default-src 'self'"));
    assert!(csp.contains("style-src 'self'"));
    assert!(csp.contains("script-src 'self'"));
    assert!(!csp.contains("unsafe-inline"));
}

#[tokio::test]
async fn search_query_is_escaped() {
    let (status, _, body) = get("/search?q=%3Cscript%3Ealert(1)%3C%2Fscript%3E").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("<script>alert(1)</script>"), "{body}");
    // Askama 0.14 escapes with numeric entities; older versions used &lt;.
    assert!(
        body.contains("&#60;script&#62;") || body.contains("&lt;script&gt;"),
        "{body}"
    );
    assert!(!body.contains("<script>alert(1)</script>"));
    assert!(body.contains("data-theme="));
}

#[tokio::test]
async fn theme_comes_from_cookie_then_query() {
    let mut headers = HeaderMap::new();
    headers.insert(header::COOKIE, HeaderValue::from_static("lw_theme=dark"));
    let (_, _, body) = get_with("/", headers.clone()).await;
    assert!(body.contains("data-theme=\"dark\""));

    headers.insert(header::COOKIE, HeaderValue::from_static("lw_theme=light"));
    let (_, _, body) = get_with("/?theme=dark", headers).await;
    assert!(body.contains("data-theme=\"dark\""));
}

#[tokio::test]
async fn unknown_ids_are_404_with_chrome() {
    for route in ["/items/does-not-exist", "/collections/nope", "/tags/nope"] {
        let (status, _, body) = get(route).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{route}");
        assert!(body.contains("data-theme="), "{route}");
        assert!(body.contains("class=\"skip\" href=\"#main\""), "{route}");
        assert!(body.contains("Not found"), "{route}");
    }
}

#[tokio::test]
async fn static_assets_are_cached_and_etagged() {
    let (status, headers, body) = get("/static/design-system.css").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("--paper-0"));
    assert_eq!(
        headers.get(header::CACHE_CONTROL).unwrap(),
        "public, max-age=3600"
    );
    let etag = headers.get(header::ETAG).unwrap().clone();

    let mut request = Request::builder()
        .uri("/static/design-system.css")
        .body(Body::empty())
        .unwrap();
    request
        .headers_mut()
        .insert(header::IF_NONE_MATCH, etag.clone());
    let response = localwayback_ui::app().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(response.headers().get(header::ETAG).unwrap(), &etag);
}

#[tokio::test]
async fn index_renders_a_thousand_times_quickly() {
    let started = Instant::now();
    for _ in 0..1_000 {
        let (status, _, body) = get("/").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("<h1 class=\"t-title\">Archive</h1>"));
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed.as_secs() < 2,
        "1000 index renders took {elapsed:?}, over the 2 s guard"
    );
}
