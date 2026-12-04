//! Admin half of the server-rendered UI.
//!
//! Every screen is a plain axum handler rendering an askama template. State is
//! fixture data (`crate::fixtures::admin::AdminState`) so this shard builds and tests on its
//! own; the core crate swaps the fixture rows for repository queries.

use std::sync::Arc;

use crate::fixtures::admin::{AdminState, Blob};
use askama::Template;
use axum::Router;
use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header, request::Parts};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use rust_embed::RustEmbed;
use serde::Deserialize;
use time::OffsetDateTime;
use time::macros::format_description;
use tower_http::set_header::SetResponseHeaderLayer;

/// Content security policy for every admin response. No inline script, no
/// inline style: theme boot lives in `/static/theme.js`.
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
font-src 'self'; connect-src 'self'; form-action 'self'; base-uri 'self'; frame-ancestors 'self'";

/// Admin routes. Mount this on the core server router with `.merge(...)`.
pub fn router() -> Router {
    Router::new()
        .route("/admin", get(overview))
        .route("/admin/users", get(users))
        .route("/admin/audit", get(audit))
        .route("/admin/backups", get(backups))
        .route("/admin/config", get(config))
        .route("/admin/logs", get(logs))
        .route("/admin/blobs/{hash}", get(blob))
        .route("/admin/crawl", get(crawl))
        .route("/admin/integrity", get(integrity))
        .route("/admin/torrents", get(torrents))
        .route("/admin/takedowns", get(takedowns))
        .route("/jobs", get(jobs))
        .route("/preferences", get(preferences))
        .with_state(Arc::new(AdminState::fixtures()))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(CSP),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
}

/// Static assets this shard owns. Standalone use mounts both routers; at merge
/// time the core static route takes over and this one is dropped.
pub fn static_router() -> Router {
    Router::new()
        .route("/static/design-system.css", get(design_system_css))
        .route("/static/shard.css", get(shard_css))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(CSP),
        ))
}

#[derive(RustEmbed)]
#[folder = "static/"]
struct Assets;

async fn design_system_css() -> Response {
    asset("design-system.css")
}

async fn shard_css() -> Response {
    asset("shard.css")
}

fn asset(name: &str) -> Response {
    match Assets::get(name) {
        Some(file) => (
            [
                (header::CONTENT_TYPE, "text/css; charset=utf-8"),
                (header::CACHE_CONTROL, "public, max-age=300"),
            ],
            file.data.into_owned(),
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

// ---------- Theme ----------

#[derive(Deserialize)]
struct ThemeQuery {
    theme: Option<String>,
}

/// Resolved theme for this request: `?theme=light|dark`, then the `lw_theme`
/// cookie, then light. Server-side rendering means no flash and no JS needed.
struct Theme(&'static str);

impl<S> FromRequestParts<S> for Theme
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(resolve_theme(parts)))
    }
}

fn resolve_theme(parts: &Parts) -> &'static str {
    if let Ok(Query(query)) = Query::<ThemeQuery>::try_from_uri(&parts.uri) {
        match query.theme.as_deref() {
            Some("dark") => return "dark",
            Some("light") => return "light",
            _ => {}
        }
    }
    if let Some(cookies) = parts
        .headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
    {
        for cookie in cookies.split(';') {
            match cookie.trim().strip_prefix("lw_theme=") {
                Some("dark") => return "dark",
                Some("light") => return "light",
                _ => {}
            }
        }
    }
    "light"
}

// ---------- Template shapes ----------

macro_rules! admin_page {
    ($name:ident, $template:literal) => {
        #[derive(Template)]
        #[template(path = $template)]
        struct $name<'a> {
            theme: &'a str,
            nav: &'static str,
            active: &'static str,
            state: &'a AdminState,
        }
    };
}

admin_page!(OverviewPage, "admin/overview.html");
admin_page!(UsersPage, "admin/users.html");
admin_page!(AuditPage, "admin/audit.html");
admin_page!(BackupsPage, "admin/backups.html");
admin_page!(ConfigPage, "admin/config.html");
admin_page!(CrawlPage, "admin/crawl.html");
admin_page!(IntegrityPage, "admin/integrity.html");
admin_page!(TorrentsPage, "admin/torrents.html");
admin_page!(TakedownsPage, "admin/takedowns.html");
admin_page!(JobsPage, "admin/jobs.html");

#[derive(Template)]
#[template(path = "admin/logs.html")]
struct LogsPage<'a> {
    theme: &'a str,
    nav: &'static str,
    active: &'static str,
    state: &'a AdminState,
    stamp: String,
}

#[derive(Template)]
#[template(path = "admin/blob.html")]
struct BlobPage<'a> {
    theme: &'a str,
    nav: &'static str,
    active: &'static str,
    blob: &'static Blob,
}

#[derive(Template)]
#[template(path = "admin/preferences.html")]
struct PreferencesPage<'a> {
    theme: &'a str,
    nav: &'static str,
    state: &'a AdminState,
}

#[derive(Template)]
#[template(path = "admin/not_found.html")]
struct NotFoundPage<'a> {
    theme: &'a str,
    nav: &'static str,
    active: &'static str,
    path: &'a str,
}

// ---------- Handlers ----------

async fn overview(State(state): State<Arc<AdminState>>, Theme(theme): Theme) -> Response {
    render(&OverviewPage {
        theme,
        nav: "admin",
        active: "overview",
        state: state.as_ref(),
    })
}

async fn users(State(state): State<Arc<AdminState>>, Theme(theme): Theme) -> Response {
    render(&UsersPage {
        theme,
        nav: "admin",
        active: "users",
        state: state.as_ref(),
    })
}

async fn audit(State(state): State<Arc<AdminState>>, Theme(theme): Theme) -> Response {
    render(&AuditPage {
        theme,
        nav: "admin",
        active: "audit",
        state: state.as_ref(),
    })
}

async fn backups(State(state): State<Arc<AdminState>>, Theme(theme): Theme) -> Response {
    render(&BackupsPage {
        theme,
        nav: "admin",
        active: "backups",
        state: state.as_ref(),
    })
}

async fn config(State(state): State<Arc<AdminState>>, Theme(theme): Theme) -> Response {
    render(&ConfigPage {
        theme,
        nav: "admin",
        active: "config",
        state: state.as_ref(),
    })
}

async fn logs(State(state): State<Arc<AdminState>>, Theme(theme): Theme) -> Response {
    render(&LogsPage {
        theme,
        nav: "admin",
        active: "logs",
        state: state.as_ref(),
        stamp: stamp(),
    })
}

async fn blob(
    State(state): State<Arc<AdminState>>,
    Theme(theme): Theme,
    Path(hash): Path<String>,
) -> Response {
    match state.find_blob(&hash) {
        Some(found) => render(&BlobPage {
            theme,
            nav: "admin",
            active: "blob",
            blob: found,
        }),
        None => not_found(theme, format!("/admin/blobs/{hash}")),
    }
}

async fn crawl(State(state): State<Arc<AdminState>>, Theme(theme): Theme) -> Response {
    render(&CrawlPage {
        theme,
        nav: "admin",
        active: "crawl",
        state: state.as_ref(),
    })
}

async fn integrity(State(state): State<Arc<AdminState>>, Theme(theme): Theme) -> Response {
    render(&IntegrityPage {
        theme,
        nav: "admin",
        active: "integrity",
        state: state.as_ref(),
    })
}

async fn torrents(State(state): State<Arc<AdminState>>, Theme(theme): Theme) -> Response {
    render(&TorrentsPage {
        theme,
        nav: "admin",
        active: "torrents",
        state: state.as_ref(),
    })
}

async fn takedowns(State(state): State<Arc<AdminState>>, Theme(theme): Theme) -> Response {
    render(&TakedownsPage {
        theme,
        nav: "admin",
        active: "takedowns",
        state: state.as_ref(),
    })
}

async fn jobs(State(state): State<Arc<AdminState>>, Theme(theme): Theme) -> Response {
    render(&JobsPage {
        theme,
        nav: "admin",
        active: "jobs",
        state: state.as_ref(),
    })
}

async fn preferences(State(state): State<Arc<AdminState>>, Theme(theme): Theme) -> Response {
    render(&PreferencesPage {
        theme,
        nav: "admin",
        state: state.as_ref(),
    })
}

fn render<T: Template>(page: &T) -> Response {
    match page.render() {
        Ok(body) => Html(body).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn not_found(theme: &str, path: String) -> Response {
    match (NotFoundPage {
        theme,
        nav: "admin",
        active: "overview",
        path: &path,
    })
    .render()
    {
        Ok(body) => (StatusCode::NOT_FOUND, Html(body)).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn stamp() -> String {
    const FORMAT: &[time::format_description::FormatItem<'static>] =
        format_description!("[hour]:[minute]:[second]");
    OffsetDateTime::now_utc()
        .format(FORMAT)
        .unwrap_or_else(|_| String::from("--:--:--"))
}
