//! Content shard: git browsing, torrents, export, ingest and upload.
//!
//! `router()` is the whole shard. It owns `ContentState` (fixtures today, a
//! repository handle later) and every handler. Templates extend
//! `_shard_base.html`, which becomes `base.html` at merge.

use crate::fixtures::content as fixture_data;

use std::sync::Arc;

use askama::Template;
use axum::{
    Router,
    extract::{Extension, Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use rust_embed::RustEmbed;
use tower_http::set_header::SetResponseHeaderLayer;

use fixture_data::{
    ContentState as Fixtures, GitRepo, Ingest, Issue, Pull, Releases, TorrentDetail, TorrentIndex,
    Wiki,
};

/// Static assets owned by this shard. The integrator serves these from the
/// core `/static/*` handler; the shard deliberately does not add a route.
#[derive(RustEmbed)]
#[folder = "static/"]
pub struct Assets;

/// Look up one embedded shard asset by file name.
pub fn asset(name: &str) -> Option<rust_embed::EmbeddedFile> {
    Assets::get(name)
}

pub struct ContentState {
    data: Fixtures,
}

impl ContentState {
    fn fixtures() -> Self {
        Self {
            data: fixture_data::state(),
        }
    }
}

#[derive(Clone, Copy)]
struct Theme(&'static str);

/// Override order: `?theme=` for one load, then the `lw_theme` cookie, then light.
fn theme_for(query: Option<&str>, headers: &HeaderMap) -> &'static str {
    if let Some(q) = query {
        for pair in q.split('&') {
            if let Some(v) = pair.strip_prefix("theme=") {
                if v == "dark" {
                    return "dark";
                }
                if v == "light" {
                    return "light";
                }
            }
        }
    }
    if let Some(cookie) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        for part in cookie.split(';') {
            if let Some(v) = part.trim().strip_prefix("lw_theme=") {
                if v == "dark" {
                    return "dark";
                }
                if v == "light" {
                    return "light";
                }
            }
        }
    }
    "light"
}

async fn with_theme(mut req: Request, next: Next) -> Response {
    let theme = theme_for(req.uri().query(), req.headers());
    req.extensions_mut().insert(Theme(theme));
    next.run(req).await
}

const CSP: &str = "default-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; frame-ancestors 'self'";

/// Build the content router.
pub fn router() -> Router {
    let state = Arc::new(ContentState::fixtures());
    Router::new()
        .route("/git/{source}/{owner}/{repo}", get(git_repo))
        .route(
            "/git/{source}/{owner}/{repo}/issues/{number}",
            get(git_issue),
        )
        .route("/git/{source}/{owner}/{repo}/pulls/{number}", get(git_pull))
        .route("/git/{source}/{owner}/{repo}/releases", get(git_releases))
        .route("/git/{source}/{owner}/{repo}/wiki/{page}", get(git_wiki))
        .route("/torrents", get(torrents))
        .route("/torrents/{infohash}", get(torrent))
        .route("/export", get(export))
        .route("/web", get(web))
        .route("/web/{timestamp}/{url}", get(web_replay))
        .route("/web/timemap/{url}", get(timemap))
        .route("/ingest", get(ingest))
        .layer(middleware::from_fn(with_theme))
        .layer(SetResponseHeaderLayer::overriding(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(CSP),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::REFERRER_POLICY,
            HeaderValue::from_static("same-origin"),
        ))
        .with_state(state)
}

fn render<T: Template>(t: T) -> Response {
    match t.render() {
        Ok(html) => Html(html).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Html(
                "<!doctype html><title>Render error</title><p>Template render failed.</p>"
                    .to_owned(),
            ),
        )
            .into_response(),
    }
}

fn not_found(theme: &'static str, heading: &'static str, detail: &'static str) -> Response {
    let mut res = render(NotFoundTmpl {
        theme,
        nav: "",
        heading,
        detail,
    });
    *res.status_mut() = StatusCode::NOT_FOUND;
    res
}

fn matches_repo(state: &ContentState, source: &str, owner: &str, repo: &str) -> bool {
    source == state.data.repo.source
        && owner == state.data.repo.owner
        && repo == state.data.repo.repo
}

// ---------------------------------------------------------------- git screens

#[derive(Template)]
#[template(path = "content/git_repo.html")]
struct GitRepoTmpl<'a> {
    theme: &'static str,
    nav: &'static str,
    repo: &'a GitRepo,
}

async fn git_repo(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
    Path((source, owner, repo)): Path<(String, String, String)>,
) -> Response {
    if !matches_repo(&state, &source, &owner, &repo) {
        return not_found(
            theme,
            "Repository not archived",
            "There is no snapshot for this repository in the archive.",
        );
    }
    render(GitRepoTmpl {
        theme,
        nav: "git",
        repo: &state.data.repo,
    })
}

#[derive(Template)]
#[template(path = "content/git_issue.html")]
struct IssueTmpl<'a> {
    theme: &'static str,
    nav: &'static str,
    issue: &'a Issue,
}

async fn git_issue(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
    Path((source, owner, repo, number)): Path<(String, String, String, String)>,
) -> Response {
    if !matches_repo(&state, &source, &owner, &repo) {
        return not_found(
            theme,
            "Repository not archived",
            "There is no snapshot for this repository in the archive.",
        );
    }
    if number != state.data.issue.number.to_string() {
        return not_found(
            theme,
            "Issue not archived",
            "That issue number is not in this snapshot.",
        );
    }
    render(IssueTmpl {
        theme,
        nav: "git",
        issue: &state.data.issue,
    })
}

#[derive(Template)]
#[template(path = "content/git_pr.html")]
struct PullTmpl<'a> {
    theme: &'static str,
    nav: &'static str,
    pull: &'a Pull,
}

async fn git_pull(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
    Path((source, owner, repo, number)): Path<(String, String, String, String)>,
) -> Response {
    if !matches_repo(&state, &source, &owner, &repo) {
        return not_found(
            theme,
            "Repository not archived",
            "There is no snapshot for this repository in the archive.",
        );
    }
    if number != state.data.pull.number.to_string() {
        return not_found(
            theme,
            "Pull request not archived",
            "That pull request number is not in this snapshot.",
        );
    }
    render(PullTmpl {
        theme,
        nav: "git",
        pull: &state.data.pull,
    })
}

#[derive(Template)]
#[template(path = "content/git_release.html")]
struct ReleasesTmpl<'a> {
    theme: &'static str,
    nav: &'static str,
    releases: &'a Releases,
}

async fn git_releases(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
    Path((source, owner, repo)): Path<(String, String, String)>,
) -> Response {
    if !matches_repo(&state, &source, &owner, &repo) {
        return not_found(
            theme,
            "Repository not archived",
            "There is no snapshot for this repository in the archive.",
        );
    }
    render(ReleasesTmpl {
        theme,
        nav: "git",
        releases: &state.data.releases,
    })
}

#[derive(Template)]
#[template(path = "content/git_wiki.html")]
struct WikiTmpl<'a> {
    theme: &'static str,
    nav: &'static str,
    wiki: &'a Wiki,
}

async fn git_wiki(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
    Path((source, owner, repo, page)): Path<(String, String, String, String)>,
) -> Response {
    if !matches_repo(&state, &source, &owner, &repo) {
        return not_found(
            theme,
            "Repository not archived",
            "There is no snapshot for this repository in the archive.",
        );
    }
    if page != "installation" {
        return not_found(
            theme,
            "Wiki page not archived",
            "That wiki page is not in this snapshot.",
        );
    }
    render(WikiTmpl {
        theme,
        nav: "git",
        wiki: &state.data.wiki,
    })
}

// -------------------------------------------------------------------- torrents

#[derive(Template)]
#[template(path = "content/torrents.html")]
struct TorrentsTmpl<'a> {
    theme: &'static str,
    nav: &'static str,
    index: &'a TorrentIndex,
}

async fn torrents(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
) -> Response {
    render(TorrentsTmpl {
        theme,
        nav: "torrents",
        index: &state.data.index,
    })
}

#[derive(Template)]
#[template(path = "content/torrent.html")]
struct TorrentTmpl<'a> {
    theme: &'static str,
    nav: &'static str,
    t: &'a TorrentDetail,
}

async fn torrent(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
    Path(infohash): Path<String>,
) -> Response {
    match state.data.torrents.iter().find(|t| t.hash == infohash) {
        Some(t) => render(TorrentTmpl {
            theme,
            nav: "torrents",
            t,
        }),
        None => not_found(
            theme,
            "Torrent not indexed",
            "No torrent with that info hash is in this archive.",
        ),
    }
}

// ---------------------------------------------------------- export and ingest

#[derive(Template)]
#[template(path = "content/export.html")]
struct ExportTmpl<'a> {
    theme: &'static str,
    nav: &'static str,
    export: &'a fixture_data::Export,
}

async fn export(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
) -> Response {
    render(ExportTmpl {
        theme,
        nav: "browse",
        export: &state.data.export,
    })
}

#[derive(Template)]
#[template(path = "content/ingest.html")]
struct IngestTmpl<'a> {
    theme: &'static str,
    nav: &'static str,
    ingest: &'a Ingest,
}

async fn ingest(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
) -> Response {
    render(IngestTmpl {
        theme,
        nav: "ingest",
        ingest: &state.data.ingest,
    })
}

#[derive(Template)]
#[template(path = "reader/wayback.html")]
struct WaybackTmpl {
    theme: &'static str,
    nav: &'static str,
    capture: WaybackCapture,
}

struct WaybackCapture {
    url: String,
    title: &'static str,
    timestamp: String,
    captured_by: &'static str,
}

async fn web(Extension(Theme(theme)): Extension<Theme>) -> Response {
    let capture = crate::fixtures::core::capture();
    render(WaybackTmpl {
        theme,
        nav: "web",
        capture: WaybackCapture {
            url: capture.url.to_string(),
            title: capture.title,
            timestamp: capture.timestamp.to_string(),
            captured_by: capture.captured_by,
        },
    })
}

async fn web_replay(
    Extension(Theme(theme)): Extension<Theme>,
    Path((timestamp, url)): Path<(String, String)>,
) -> Response {
    let capture = crate::fixtures::core::capture();
    render(WaybackTmpl {
        theme,
        nav: "web",
        capture: WaybackCapture {
            url,
            title: capture.title,
            timestamp,
            captured_by: capture.captured_by,
        },
    })
}

#[derive(Template)]
#[template(path = "reader/timemap.html")]
struct TimemapTmpl {
    theme: &'static str,
    nav: &'static str,
    target: String,
}

async fn timemap(Extension(Theme(theme)): Extension<Theme>, Path(url): Path<String>) -> Response {
    render(TimemapTmpl {
        theme,
        nav: "web",
        target: url,
    })
}

#[derive(Template)]
#[template(path = "content/not_found.html")]
struct NotFoundTmpl {
    theme: &'static str,
    nav: &'static str,
    heading: &'static str,
    detail: &'static str,
}
