//! Reader routes and screen templates. One handler per PLAN §2.1 route that
//! belongs to this worker.

use askama::Template;
use axum::Router;
use axum::extract::{Path, Query};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use serde::Deserialize;

use crate::fixtures::core;
use crate::web::theme;

#[derive(Deserialize)]
pub struct ThemeQuery {
    theme: Option<String>,
}

#[derive(Deserialize)]
pub struct SearchQuery {
    q: Option<String>,
    theme: Option<String>,
}

#[derive(Template)]
#[template(path = "reader/index.html")]
struct IndexPage {
    theme: &'static str,
    nav: &'static str,
    stats: &'static core::Stats,
}

#[derive(Template)]
#[template(path = "reader/search.html")]
struct SearchPage {
    theme: &'static str,
    nav: &'static str,
    query: String,
    total: &'static str,
    elapsed: &'static str,
}

#[derive(Template)]
#[template(path = "reader/item.html")]
struct ItemPage {
    theme: &'static str,
    nav: &'static str,
    item: &'static core::Item,
}

#[derive(Template)]
#[template(path = "reader/collections.html")]
struct CollectionsPage {
    theme: &'static str,
    nav: &'static str,
}

#[derive(Template)]
#[template(path = "reader/collection.html")]
struct CollectionPage {
    theme: &'static str,
    nav: &'static str,
    collection: &'static core::Collection,
}

#[derive(Template)]
#[template(path = "reader/tag.html")]
struct TagPage {
    theme: &'static str,
    nav: &'static str,
    tag: &'static core::Tag,
}

#[derive(Template)]
#[template(path = "reader/wayback.html")]
struct WaybackPage {
    theme: &'static str,
    nav: &'static str,
    capture: CaptureView,
}

#[derive(Template)]
#[template(path = "reader/timemap.html")]
struct TimemapPage {
    theme: &'static str,
    nav: &'static str,
    target: String,
}

#[derive(Template)]
#[template(path = "reader/not_found.html")]
struct NotFoundPage {
    theme: &'static str,
    nav: &'static str,
    path: String,
}

pub struct CaptureView {
    pub url: String,
    pub title: &'static str,
    pub timestamp: String,
    pub captured_by: &'static str,
}

fn render<T: Template>(template: T) -> Response {
    match template.render() {
        Ok(body) => Html(body).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "template rendering failed\n",
        )
            .into_response(),
    }
}

fn not_found(headers: &HeaderMap, requested: Option<&str>, path: String) -> Response {
    let page = NotFoundPage {
        theme: theme::resolve(headers, requested),
        nav: "",
        path,
    };
    let mut response = render(page);
    *response.status_mut() = StatusCode::NOT_FOUND;
    response
}

pub fn router() -> Router {
    Router::new()
        .route("/", get(index))
        .route("/search", get(search))
        .route("/items/{id}", get(item))
        .route("/collections", get(collections))
        .route("/collections/{slug}", get(collection))
        .route("/tags/{tag}", get(tag))
        .route("/web", get(web))
        .route("/web/{timestamp}/{url}", get(web_replay))
        .route("/web/timemap/{url}", get(timemap))
        .route("/healthz", get(healthz))
}

pub async fn index(headers: HeaderMap, Query(query): Query<ThemeQuery>) -> Response {
    render(IndexPage {
        theme: theme::resolve(&headers, query.theme.as_deref()),
        nav: "browse",
        stats: core::stats(),
    })
}

pub async fn search(headers: HeaderMap, Query(query): Query<SearchQuery>) -> Response {
    let q = query.q.unwrap_or_else(|| "cornell 1977".to_string());
    render(SearchPage {
        theme: theme::resolve(&headers, query.theme.as_deref()),
        nav: "browse",
        query: q,
        total: core::search_total(),
        elapsed: core::search_elapsed(),
    })
}

pub async fn item(
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<ThemeQuery>,
) -> Response {
    match core::item(&id) {
        Some(item) => render(ItemPage {
            theme: theme::resolve(&headers, query.theme.as_deref()),
            nav: "browse",
            item,
        }),
        None => not_found(&headers, query.theme.as_deref(), format!("/items/{id}")),
    }
}

pub async fn collections(headers: HeaderMap, Query(query): Query<ThemeQuery>) -> Response {
    render(CollectionsPage {
        theme: theme::resolve(&headers, query.theme.as_deref()),
        nav: "browse",
    })
}

pub async fn collection(
    headers: HeaderMap,
    Path(slug): Path<String>,
    Query(query): Query<ThemeQuery>,
) -> Response {
    match core::collection(&slug) {
        Some(collection) => render(CollectionPage {
            theme: theme::resolve(&headers, query.theme.as_deref()),
            nav: "browse",
            collection,
        }),
        None => not_found(
            &headers,
            query.theme.as_deref(),
            format!("/collections/{slug}"),
        ),
    }
}

pub async fn tag(
    headers: HeaderMap,
    Path(tag): Path<String>,
    Query(query): Query<ThemeQuery>,
) -> Response {
    match core::tag(&tag) {
        Some(found) => render(TagPage {
            theme: theme::resolve(&headers, query.theme.as_deref()),
            nav: "browse",
            tag: found,
        }),
        None => not_found(&headers, query.theme.as_deref(), format!("/tags/{tag}")),
    }
}

pub async fn web(headers: HeaderMap, Query(query): Query<ThemeQuery>) -> Response {
    let capture = core::capture();
    render(WaybackPage {
        theme: theme::resolve(&headers, query.theme.as_deref()),
        nav: "web",
        capture: CaptureView {
            url: capture.url.to_string(),
            title: capture.title,
            timestamp: capture.timestamp.to_string(),
            captured_by: capture.captured_by,
        },
    })
}

pub async fn web_replay(
    headers: HeaderMap,
    Path((timestamp, url)): Path<(String, String)>,
    Query(query): Query<ThemeQuery>,
) -> Response {
    let capture = core::capture();
    render(WaybackPage {
        theme: theme::resolve(&headers, query.theme.as_deref()),
        nav: "web",
        capture: CaptureView {
            url,
            title: capture.title,
            timestamp,
            captured_by: capture.captured_by,
        },
    })
}

pub async fn timemap(
    headers: HeaderMap,
    Path(url): Path<String>,
    Query(query): Query<ThemeQuery>,
) -> Response {
    render(TimemapPage {
        theme: theme::resolve(&headers, query.theme.as_deref()),
        nav: "web",
        target: url,
    })
}

pub async fn healthz() -> Response {
    (
        StatusCode::OK,
        [("content-type", "text/plain; charset=utf-8")],
        "ok\n",
    )
        .into_response()
}

pub async fn fallback(headers: HeaderMap, uri: Uri, Query(query): Query<ThemeQuery>) -> Response {
    not_found(&headers, query.theme.as_deref(), uri.path().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    static POISONED: core::Stats = core::Stats {
        items: "<script>alert(1)</script>",
        captures: "1.92 million",
        repos: "64",
        tiers: "three",
    };

    #[test]
    fn fixture_string_is_escaped() {
        let page = IndexPage {
            theme: "light",
            nav: "browse",
            stats: &POISONED,
        };
        let html = page.render().expect("render index");
        assert!(!html.contains("<script>alert(1)</script>"));
        // Askama 0.14 escapes with numeric entities; older versions used &lt;.
        assert!(html.contains("&#60;script&#62;") || html.contains("&lt;script&gt;"));
    }
}
