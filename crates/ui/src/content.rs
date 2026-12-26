//! Content shard: git browsing, ingest and upload.
//!
//! `router_with_state()` is the whole shard. It owns `ContentState` (the live
//! application state) and every handler.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use std::path::Path as FsPath;

use localwayback_app::AppState;
use localwayback_torrent::gate;

use askama::Template;
use askama::filters::Safe;
use axum::{
    Router,
    body::Body,
    extract::{Extension, Form, Multipart, Path, Query, RawQuery, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use localwayback_auth::AuthPrincipal;
use localwayback_auth::{Caller, Viewer};
use localwayback_core::Access;
use localwayback_core::domain::Origin;
use localwayback_core::ids::new_id;
use localwayback_core::repos::{collections, replicas};
use localwayback_crawl::{CaptureReach, CrawlError, CrawlService, UrlSeedRunState, WatchSchedule};
use localwayback_git::jobs::GIT_REPO_SYNC;
use localwayback_git::{
    GitService, GitSettings, browse, looks_like_git_repo_url, store as git_store, wiki_slug,
};
use localwayback_ingest::IngestRequest;
use localwayback_torrent::{MAX_TORRENT_BYTES, SourceSpec, TorrentService};
use rust_embed::RustEmbed;
use tokio_util::io::ReaderStream;
use tower_http::set_header::SetResponseHeaderLayer;

use serde::Serialize;

use pulldown_cmark::{Options as MdOptions, Parser as MdParser, html as md_html};

use localwayback_ia::{
    CdxRequest, IaClient, IaError, IaService, ItemRequest, canonical as ia_canonical,
    replay as ia_replay, repo as ia_repo, url_key_variants,
};
use serde::Deserialize;
use url::{Host, Url};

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
    app: Arc<AppState>,
}

impl ContentState {
    fn live(app: Arc<AppState>) -> Self {
        Self { app }
    }

    fn app(&self) -> &Arc<AppState> {
        &self.app
    }
}

#[derive(Clone, Copy)]
struct Theme(&'static str);

/// Override order: `?theme=` for one load, then the `lw_theme` cookie, then light.
async fn with_theme(mut req: Request, next: Next) -> Response {
    let requested = req.uri().query().and_then(|query| {
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix("theme="))
    });
    let theme = crate::web::theme::resolve(req.headers(), requested);
    req.extensions_mut().insert(Theme(theme));
    next.run(req).await
}

const CSP: &str = "default-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; frame-ancestors 'self'";
/// Raw replay documents are always sandboxed, whether they are framed or opened
/// directly. The iframe attribute mirrors these allowances so a browser that
/// ignores one is still constrained by the other. Archived CSS is allowed,
/// including inline `<style>` blocks, or every page renders as bare text.
/// Scripts stay blocked: archived JavaScript must not run with this origin.
const REPLAY_CSP: &str = "sandbox allow-forms allow-same-origin allow-popups; \
     default-src 'none'; img-src 'self' data: blob:; style-src 'self' 'unsafe-inline'; \
     font-src 'self' data:; media-src 'self' data:; frame-src 'self'; frame-ancestors 'self'";
/// CSP for rewritten archived documents served from the isolated replay origin.
/// Scripts are allowed because the replay origin has no admin session.
const REPLAY_ORIGIN_CSP: &str = "sandbox allow-scripts allow-same-origin allow-forms; \
     default-src 'self' data: blob:; script-src 'self' 'unsafe-inline' 'unsafe-eval'; \
     style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; \
     font-src 'self' data:; media-src 'self' data: blob:; connect-src 'self'; \
     form-action 'self'; object-src 'none'; frame-src 'self'; worker-src 'none'; \
     base-uri 'self'; frame-ancestors ";

/// Marker inserted on requests served by the isolated replay listener. The
/// private field keeps other routers from accidentally constructing it; use
/// [`attach_replay_origin`].
#[derive(Debug, Clone, Copy)]
pub struct ReplayOrigin(());

/// Attach the replay-origin marker to a request inside the replay listener
/// middleware.
pub fn attach_replay_origin(request: &mut Request) {
    request.extensions_mut().insert(ReplayOrigin(()));
}

fn server_origin(app: &AppState) -> String {
    Url::parse(&app.config.server.base_url)
        .ok()
        .map(|url| url.origin().ascii_serialization())
        .filter(|origin| origin != "null")
        .unwrap_or_else(|| app.config.server.base_url.trim_end_matches('/').to_string())
}

fn replay_origin_value(app: &AppState) -> Option<String> {
    let base = app.config.wayback.replay_base_url_trimmed()?;
    Some(
        Url::parse(base)
            .ok()
            .map(|url| url.origin().ascii_serialization())
            .filter(|origin| origin != "null")
            .unwrap_or_else(|| base.to_string()),
    )
}

fn merge_frame_src(base_csp: &str, origin: &str) -> String {
    let mut directives: Vec<String> = Vec::new();
    let mut replaced = false;
    for directive in base_csp
        .split(';')
        .map(str::trim)
        .filter(|directive| !directive.is_empty())
    {
        if directive.split_whitespace().next() == Some("frame-src") {
            directives.push(format!("frame-src {origin}"));
            replaced = true;
        } else {
            directives.push(directive.to_string());
        }
    }
    if !replaced {
        directives.push(format!("frame-src {origin}"));
    }
    directives.join("; ")
}

fn ui_csp(app: &AppState) -> String {
    match replay_origin_value(app) {
        Some(origin) => merge_frame_src(CSP, &origin),
        None => CSP.to_string(),
    }
}

fn ui_csp_for(scripted: bool, app: &AppState) -> String {
    if scripted {
        ui_csp(app)
    } else {
        CSP.to_string()
    }
}

fn replay_origin_csp(app: &AppState) -> String {
    format!("{REPLAY_ORIGIN_CSP}{} 'self'", server_origin(app))
}

/// Single source of truth for whether replay-origin tokens are required and
/// minted for this process.
fn replay_auth_enabled(app: &AppState) -> bool {
    app.auth_enabled
}

fn normalize_host(raw: &str) -> String {
    let trimmed = raw.trim();
    let host = if let Some(rest) = trimmed.strip_prefix('[') {
        rest.find(']').map_or(trimmed, |end| &rest[..end])
    } else if trimmed.matches(':').count() > 1 {
        trimmed
    } else {
        match trimmed.rsplit_once(':') {
            Some((host, port)) if port.chars().all(|ch| ch.is_ascii_digit()) => host,
            _ => trimmed,
        }
    };
    host.trim_end_matches('.').to_ascii_lowercase()
}

fn request_host(
    headers: &HeaderMap,
    authority: Option<&axum::http::uri::Authority>,
) -> Option<String> {
    if let Some(value) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(normalize_host(value));
    }
    authority.map(|authority| normalize_host(authority.host()))
}

fn host_from_url(base: &str) -> Option<String> {
    let url = Url::parse(base).ok()?;
    let host = url.host_str()?;
    Some(normalize_host(host))
}

fn ui_replay_routes() -> Router<Arc<ContentState>> {
    Router::new()
        .route("/web/timegate/{*url}", get(timegate))
        .route("/web/{timestamp}/{*url}", get(web_replay))
}

fn replay_origin_routes() -> Router<Arc<ContentState>> {
    Router::new()
        .route("/web/timegate/{*url}", get(timegate))
        .route("/web/{timestamp}/{*url}", get(web_replay))
        .route("/r/{token}/{timestamp}/{*url}", get(web_replay_token))
        .route("/__lw/replay.js", get(replay_shim))
}

/// Replay-origin router used only by the separate replay listener. Never
/// mount this on the UI origin: it exposes `/r/...`, the shim and scripted
/// replay CSP.
pub fn replay_router(app: Arc<AppState>) -> Router {
    let state = Arc::new(ContentState::live(app.clone()));
    replay_origin_routes()
        .layer(middleware::from_fn(with_theme))
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::REFERRER_POLICY,
            HeaderValue::from_static("same-origin"),
        ))
        .layer(Extension(app))
        .with_state(state)
}

/// Build the content router with the real application state.
pub fn router_with_state(app: Arc<AppState>) -> Router {
    let state = Arc::new(ContentState::live(app.clone()));
    // Replay responses own their CSP: the outer frame and the inner archived
    // document need different policies, so they are layered separately.
    let content = Router::new()
        .route("/git", get(git_index))
        .route("/git/add", post(git_add))
        .route("/git/{source}/{owner}/{repo}/sync", post(git_sync_now))
        .route("/git/{source}/{owner}/{repo}/tree/{*path}", get(git_tree))
        .route("/git/{source}/{owner}/{repo}/blob/{*path}", get(git_blob))
        .route("/git/{source}/{owner}/{repo}/commits", get(git_commits))
        .route(
            "/git/{source}/{owner}/{repo}/commits/{sha}",
            get(git_commit),
        )
        .route("/git/{source}/{owner}/{repo}/issues", get(git_issues))
        .route("/git/{source}/{owner}/{repo}/pulls", get(git_pulls))
        .route("/git/{source}/{owner}/{repo}", get(git_repo))
        .route(
            "/git/{source}/{owner}/{repo}/issues/{number}",
            get(git_issue),
        )
        .route(
            "/git/{source}/{owner}/{repo}/issues/{number}/raw",
            get(git_issue_raw),
        )
        .route("/git/{source}/{owner}/{repo}/pulls/{number}", get(git_pull))
        .route(
            "/git/{source}/{owner}/{repo}/pulls/{number}/raw",
            get(git_pull_raw),
        )
        .route("/git/{source}/{owner}/{repo}/releases", get(git_releases))
        .route(
            "/git/{source}/{owner}/{repo}/discussions",
            get(git_discussions),
        )
        .route(
            "/git/{source}/{owner}/{repo}/discussions/{number}",
            get(git_discussion),
        )
        .route("/git/{source}/{owner}/{repo}/wiki/{page}", get(git_wiki))
        .route(
            "/git/{source}/{owner}/{repo}/attachments/{id}",
            get(git_attachment),
        )
        .route("/web", get(web))
        .route("/web/site", get(web_site))
        .route("/web/backfill", post(web_backfill))
        .route("/web/capture", post(web_capture))
        .route("/web/watch", post(web_watch))
        .route("/web/timemap/{*url}", get(timemap))
        .route("/ingest", get(ingest))
        .route("/ingest/ia", get(ingest_ia_redirect).post(ingest_enqueue))
        .route(
            "/ingest/warc",
            get(ingest_warc_redirect).post(ingest_warc_upload),
        )
        .route("/ingest/files", get(ingest_files_redirect))
        .route("/ingest/folder", get(ingest_folder_redirect))
        .route(
            "/ingest/torrent",
            get(ingest_torrent_page).post(ingest_torrent_upload),
        )
        .layer(SetResponseHeaderLayer::overriding(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(CSP),
        ));
    let replay = ui_replay_routes();
    let router = content
        .merge(replay)
        .layer(middleware::from_fn(with_theme))
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::REFERRER_POLICY,
            HeaderValue::from_static("same-origin"),
        ));
    router.layer(Extension(app)).with_state(state)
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

// ------------------------------------------------------------ live git views
//
// Owned view structs consumed by the shared templates.

#[derive(Serialize)]
struct LiveLabel {
    text: String,
    dot: String,
}

#[derive(Serialize)]
struct LiveSnapshot {
    date: String,
    sha: String,
    size: String,
    selected: bool,
}

#[derive(Serialize)]
struct LiveTreeEntry {
    name: String,
    dir: bool,
    message: String,
    date: String,
}

#[derive(Serialize)]
struct LiveThreadRow {
    kind: String,
    title: String,
    number: String,
    labels: Vec<LiveLabel>,
    by_line: String,
    state_kind: String,
    state_label: String,
    comments: u32,
    updated: String,
    selected: bool,
    gone: bool,
    href: String,
}

#[derive(Serialize)]
struct LiveCommitRow {
    message: String,
    by: String,
    date: String,
    sha: String,
}

#[derive(Serialize)]
struct LiveReplica {
    tier: String,
    icon: String,
    verified_at: String,
}

#[derive(Serialize)]
struct LiveTabs {
    commits: u32,
    issues: u32,
    pulls: u32,
    releases: u32,
    discussions: u32,
    wiki: u32,
}

#[derive(Serialize)]
struct LiveWikiNav {
    name: String,
    href: String,
    current: bool,
}

#[derive(Serialize)]
struct LiveGitRepo {
    source: String,
    owner: String,
    repo: String,
    description: String,
    upstream_url: String,
    language: String,
    licence: String,
    stars: String,
    branches: String,
    branch: String,
    replica_kind: String,
    replica_label: String,
    snapshot_date: String,
    snapshot_time: String,
    head: String,
    checked: String,
    head_message: String,
    head_by: String,
    head_date: String,
    tabs: LiveTabs,
    snapshots: Vec<LiveSnapshot>,
    tree: Vec<LiveTreeEntry>,
    readme_html: String,
    has_readme: bool,
    readme_note: String,
    readme_issue: String,
    threads: Vec<LiveThreadRow>,
    open_threads: u32,
    commits: Vec<LiveCommitRow>,
    replicas: Vec<LiveReplica>,
    wiki_pages: Vec<LiveWikiNav>,
    wiki_href: String,
}

#[derive(Serialize)]
struct GitCommitRowView {
    sha: String,
    href: String,
    message: String,
    by: String,
    date: String,
}

struct GitCommitsView {
    source: String,
    owner: String,
    repo: String,
    commits: Vec<GitCommitRowView>,
    total: u32,
    page: i64,
    pages: i64,
    previous_href: String,
    next_href: String,
}

struct GitCommitDetailView {
    source: String,
    owner: String,
    repo: String,
    sha: String,
    message: String,
    author: String,
    date: String,
    body: String,
    stat: String,
}

struct GitThreadListView {
    source: String,
    owner: String,
    repo: String,
    heading: String,
    singular: String,
    items: Vec<LiveThreadRow>,
}

#[derive(Template)]
#[template(path = "content/git_commits_live.html")]
struct LiveCommitsTmpl<'a> {
    theme: &'static str,
    nav: &'static str,
    commits: &'a GitCommitsView,
}

#[derive(Template)]
#[template(path = "content/git_commit_live.html")]
struct LiveCommitTmpl<'a> {
    theme: &'static str,
    nav: &'static str,
    commit: &'a GitCommitDetailView,
}

#[derive(Template)]
#[template(path = "content/git_threads_live.html")]
struct LiveThreadsTmpl<'a> {
    theme: &'static str,
    nav: &'static str,
    list: &'a GitThreadListView,
}

#[derive(Serialize)]
struct LiveAttachment {
    name: String,
    size: String,
    note: String,
    replicas: String,
}

#[derive(Serialize)]
struct LiveIssueEvent {
    kind: String,
    actor: String,
    initial: String,
    when: String,
    body: String,
    role_text: String,
    role_dot: String,
    labels: Vec<LiveLabel>,
    sha: String,
    link_title: String,
    link_href: String,
    attachments: Vec<LiveAttachment>,
}

#[derive(Serialize)]
struct LiveIssue {
    source: String,
    owner: String,
    repo: String,
    number: u32,
    title: String,
    state_kind: String,
    state_label: String,
    opened_by: String,
    opened_on: String,
    closed_on: String,
    comment_count: u32,
    snapshot_date: String,
    snapshot_time: String,
    snapshot_sha: String,
    upstream: String,
    events: Vec<LiveIssueEvent>,
    attachments: Vec<LiveAttachment>,
    participants: Vec<String>,
    milestone: String,
    linked_number: String,
    linked_sha: String,
    event_count: u32,
    raw_href: String,
}

#[derive(Serialize)]
struct LivePrEvent {
    kind: String,
    actor: String,
    initial: String,
    when: String,
    body: String,
    status_kind: String,
    status_label: String,
    attach_name: String,
    attach_size: String,
}

#[derive(Serialize)]
struct LiveCheck {
    name: String,
    kind: String,
    label: String,
    log: String,
    log_href: String,
}

#[derive(Serialize)]
struct LiveChangedFile {
    path: String,
    add: u32,
    del: u32,
}

#[derive(Serialize)]
struct LivePerson {
    role: String,
    name: String,
}

#[derive(Serialize)]
struct LivePullRef {
    number: String,
    text: String,
}

#[derive(Serialize)]
struct LivePull {
    source: String,
    owner: String,
    repo: String,
    number: u32,
    title: String,
    state_kind: String,
    state_label: String,
    author: String,
    opened: String,
    merged: String,
    branch: String,
    snapshot_date: String,
    base_sha: String,
    head_sha: String,
    events: Vec<LivePrEvent>,
    checks: Vec<LiveCheck>,
    files: Vec<LiveChangedFile>,
    labels: Vec<LiveLabel>,
    people: Vec<LivePerson>,
    refs: Vec<LivePullRef>,
    raw_href: String,
    upstream: String,
    upstream_label: String,
}

#[derive(Serialize)]
struct LiveReleaseAsset {
    name: String,
    size: String,
    state_kind: String,
    state_label: String,
    note: String,
    href: String,
}

struct LiveRelease {
    tag: String,
    name: String,
    published: String,
    author: String,
    state_kind: String,
    state_label: String,
    body: Safe<String>,
    assets: Vec<LiveReleaseAsset>,
    footer: String,
}

struct LiveReleases {
    source: String,
    owner: String,
    repo: String,
    items: Vec<LiveRelease>,
}

struct LiveWikiPage {
    source: String,
    owner: String,
    repo: String,
    title: String,
    body: Safe<String>,
    snapshot: String,
    wiki_url: String,
    pages: Vec<LiveWikiNav>,
    page_count: u32,
}

struct LiveDiscussionRow {
    number: i64,
    title: String,
    category: String,
    by_line: String,
    state_kind: String,
    state_label: String,
    comments: u32,
    updated: String,
    gone: bool,
    href: String,
}

struct LiveDiscussions {
    source: String,
    owner: String,
    repo: String,
    items: Vec<LiveDiscussionRow>,
    note: String,
}

struct LiveDiscussionComment {
    actor: String,
    initial: String,
    when: String,
    body: Safe<String>,
    is_opening_post: bool,
}

struct LiveDiscussion {
    source: String,
    owner: String,
    repo: String,
    number: i64,
    title: String,
    category: String,
    state_kind: String,
    state_label: String,
    author: String,
    opened_on: String,
    comment_count: u32,
    stored_comments: u32,
    snapshot_date: String,
    snapshot_time: String,
    upstream: String,
    events: Vec<LiveDiscussionComment>,
}

#[derive(Template)]
#[template(path = "content/git_discussions_live.html")]
struct LiveDiscussionsTmpl<'a> {
    theme: &'static str,
    nav: &'static str,
    discussions: &'a LiveDiscussions,
}

#[derive(Template)]
#[template(path = "content/git_discussion_live.html")]
struct LiveDiscussionTmpl<'a> {
    theme: &'static str,
    nav: &'static str,
    discussion: &'a LiveDiscussion,
}

#[derive(Template)]
#[template(path = "content/git_releases_live.html")]
struct LiveReleasesTmpl<'a> {
    theme: &'static str,
    nav: &'static str,
    releases: &'a LiveReleases,
}

#[derive(Template)]
#[template(path = "content/git_wiki_live.html")]
struct LiveWikiTmpl<'a> {
    theme: &'static str,
    nav: &'static str,
    wiki: &'a LiveWikiPage,
}

#[derive(Template)]
#[template(path = "content/git_repo.html")]
struct LiveGitRepoTmpl<'a> {
    theme: &'static str,
    nav: &'static str,
    repo: &'a LiveGitRepo,
}

#[derive(serde::Serialize)]
struct GitTreeRow {
    name: String,
    href: String,
    dir: bool,
    size: String,
}

#[derive(Template)]
#[template(path = "content/git_tree.html")]
struct GitTreeTmpl<'a> {
    theme: &'static str,
    nav: &'static str,
    source: String,
    owner: String,
    repo: String,
    path: String,
    parent_href: Option<String>,
    entries: &'a [GitTreeRow],
}

#[derive(Template)]
#[template(path = "content/git_blob.html")]
struct GitBlobTmpl {
    theme: &'static str,
    nav: &'static str,
    source: String,
    owner: String,
    repo: String,
    path: String,
    file_name: String,
    parent_href: String,
    size: String,
    text: String,
    binary: bool,
    truncated: bool,
}

#[derive(serde::Serialize)]
struct GitIndexRow {
    source_name: String,
    source_kind: String,
    owner: String,
    name: String,
    description: String,
    head: String,
    last_fetch: Option<String>,
    counts: String,
    state_label: String,
    state_class: &'static str,
    error: String,
    active: bool,
}

#[derive(Template)]
#[template(path = "content/git_index.html")]
struct GitIndexTmpl<'a> {
    theme: &'static str,
    nav: &'static str,
    repos: &'a [GitIndexRow],
    flash: Option<WebFlash>,
    queue_available: bool,
}

#[derive(Debug, Deserialize, Default)]
struct GitIndexQuery {
    /// `owner/name`, set by the add redirect.
    added: Option<String>,
    /// `created` or `exists`.
    state: Option<String>,
    /// `queued`, `unavailable` or `failed`.
    queue: Option<String>,
    detail: Option<String>,
    error: Option<String>,
    /// `queued`, `unavailable` or `failed`, from the per-row sync button.
    sync: Option<String>,
    /// `owner/name` for the sync flash.
    repo: Option<String>,
}

fn git_index_flash(query: &GitIndexQuery) -> Option<WebFlash> {
    if let Some(error) = query.error.as_deref().filter(|error| !error.is_empty()) {
        return Some(WebFlash {
            class: "s-bad-box",
            message: error.chars().take(400).collect(),
        });
    }
    if let Some(sync) = query.sync.as_deref() {
        let repo: String = query
            .repo
            .as_deref()
            .unwrap_or("this repository")
            .chars()
            .take(200)
            .collect();
        return Some(match sync {
            "queued" => WebFlash {
                class: "s-ok-box",
                message: format!("Queued a sync for {repo}. It runs in the background."),
            },
            "unavailable" => WebFlash {
                class: "s-warn-box",
                message: "The job queue is not running, so no sync was queued.".to_string(),
            },
            _ => WebFlash {
                class: "s-warn-box",
                message: format!(
                    "The sync for {repo} could not be queued: {}",
                    query.detail.as_deref().unwrap_or("unknown error")
                ),
            },
        });
    }
    let name: String = query
        .added
        .as_deref()
        .filter(|name| !name.is_empty())?
        .chars()
        .take(200)
        .collect();
    let created = match query.state.as_deref()? {
        "created" => true,
        "exists" => false,
        _ => return None,
    };
    let (class, message) = match (query.queue.as_deref()?, created) {
        ("queued", true) => (
            "s-ok-box",
            format!(
                "Registered {name} and queued a sync. Large repositories can take several minutes; the State column on this page shows when it is running and when it finishes."
            ),
        ),
        ("queued", false) => (
            "s-info-box",
            format!("{name} is already registered. A sync was queued again."),
        ),
        ("unavailable", true) => (
            "s-warn-box",
            format!(
                "Registered {name}, but the job queue is not running, so no sync was started. Start the server with `localwayback serve`, or run `localwayback git sync` for this repository."
            ),
        ),
        ("unavailable", false) => (
            "s-warn-box",
            format!(
                "{name} is already registered. The job queue is not running, so no sync was started."
            ),
        ),
        ("failed", _) => {
            let detail: String = query
                .detail
                .as_deref()
                .unwrap_or_default()
                .chars()
                .take(300)
                .collect();
            let status = if created {
                "registered"
            } else {
                "already registered"
            };
            (
                "s-warn-box",
                format!("{name} is {status}, but the sync job could not be queued: {detail}"),
            )
        }
        _ => return None,
    };
    Some(WebFlash { class, message })
}

async fn git_index(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
    Query(query): Query<GitIndexQuery>,
) -> Response {
    let mut rows = Vec::new();
    let app = state.app();
    if let Ok(repos) = git_store::list_repos(&app.pool).await {
        let sync_states = git_store::latest_sync_states(&app.pool)
            .await
            .unwrap_or_default();
        for repo in repos {
            let releases = git_store::count_threads(&app.pool, &repo.id, "release")
                .await
                .unwrap_or(0);
            let discussions = git_store::count_threads(&app.pool, &repo.id, "discussion")
                .await
                .unwrap_or(0);
            let wiki = git_store::count_threads(&app.pool, &repo.id, "wiki_page")
                .await
                .unwrap_or(0);
            let (state_label, state_class, active) = match sync_states.get(&repo.id) {
                Some((status, _)) if status == "running" => ("syncing".to_string(), "run", true),
                Some((status, _)) if status == "queued" => ("queued".to_string(), "warn", true),
                Some((status, _)) if status == "failed" || status == "dead" => {
                    ("failed".to_string(), "bad", false)
                }
                Some((status, _)) if status == "succeeded" => ("synced".to_string(), "ok", false),
                _ if repo.last_fetch_at.is_some() => ("synced".to_string(), "ok", false),
                _ => ("not synced".to_string(), "none", false),
            };
            let mut error = sync_states
                .get(&repo.id)
                .and_then(|(_, error)| error.clone())
                .or_else(|| repo.last_error.clone())
                .unwrap_or_default()
                .replace(['\n', '\r'], " ");
            if error.chars().count() > 180 {
                error = error.chars().take(180).collect::<String>() + "…";
            }
            rows.push(GitIndexRow {
                source_name: repo.source_name,
                source_kind: repo.source_kind,
                owner: repo.owner,
                name: repo.name,
                description: repo.description.unwrap_or_default(),
                head: repo
                    .last_commit_sha
                    .map(|sha| sha.chars().take(8).collect())
                    .unwrap_or_default(),
                last_fetch: repo.last_fetch_at.map(|stamp| fmt_ms(Some(stamp), MINUTE)),
                counts: if releases + discussions + wiki == 0 {
                    String::new()
                } else {
                    format!("{releases} releases · {discussions} discussions · {wiki} wiki pages")
                },
                state_label,
                state_class,
                error,
                active,
            });
        }
    }
    let queue_available = state.app().jobs.is_some();
    render(GitIndexTmpl {
        theme,
        nav: "git",
        repos: &rows,
        flash: git_index_flash(&query),
        queue_available,
    })
}

#[derive(Debug, Deserialize, Default)]
struct GitAddForm {
    #[serde(default)]
    url: String,
    #[serde(default)]
    source: String,
}

fn git_error(message: &str) -> Response {
    Redirect::to(&format!("/git?error={}", urlencode(message))).into_response()
}

/// A registered repository and whether its sync job was queued.
struct GitRegistration {
    owner: String,
    name: String,
    created: bool,
    queue: GitQueueState,
}

enum GitQueueState {
    Queued,
    Unavailable,
    Failed(String),
}

impl GitRegistration {
    fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

/// Register `url` under `source` and queue one `git_repo_sync`. Nothing is
/// cloned here; the job does that. `Err` means nothing was registered.
async fn register_git_repo(
    app: &AppState,
    url: &str,
    source: &str,
) -> Result<GitRegistration, String> {
    let service = git_service(app);
    let (repo_id, created) = service
        .add_repository(url, source)
        .await
        .map_err(|err| err.to_string())?;
    let repo = service
        .repo(&repo_id)
        .await
        .map_err(|err| err.to_string())?;
    let queue = match &app.jobs {
        None => GitQueueState::Unavailable,
        Some(queue) => {
            let payload = serde_json::json!({ "repo_id": repo_id });
            match queue.enqueue(GIT_REPO_SYNC, &payload, 100).await {
                Ok(_) => GitQueueState::Queued,
                Err(err) => GitQueueState::Failed(err.to_string()),
            }
        }
    };
    Ok(GitRegistration {
        owner: repo.owner,
        name: repo.name,
        created,
        queue,
    })
}

/// Letters, digits, `.`, `_` and `-`: the source name is a URL path segment.
fn valid_git_source_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

fn git_service(app: &AppState) -> GitService {
    GitService::new(
        app.pool.clone(),
        app.router.clone(),
        app.data_dir.clone(),
        GitSettings::from_config(&app.config),
    )
}

fn encode_git_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn encode_git_path(path: &str) -> String {
    path.split('/')
        .map(encode_git_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn git_parent_path(path: &str) -> Option<&str> {
    path.rsplit_once('/').map(|(parent, _)| parent)
}

fn git_repo_root(source: &str, owner: &str, repo: &str) -> String {
    format!(
        "/git/{}/{}/{}",
        encode_git_segment(source),
        encode_git_segment(owner),
        encode_git_segment(repo)
    )
}

async fn git_tree(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
    Path((source, owner, repo, path)): Path<(String, String, String, String)>,
) -> Response {
    let path = path.trim_matches('/').to_string();
    let Some((app, record)) = find_repo(&state, &source, &owner, &repo).await else {
        return not_found(
            theme,
            "Repository not archived",
            "There is no snapshot for this repository in the archive.",
        );
    };
    let service = git_service(&app);
    let mut entries = match service.list_dir(&record.id, &path).await {
        Ok(entries) => entries,
        Err(err) => {
            tracing::warn!(error = %err, repo = %record.id, path, "git tree read failed");
            return not_found(
                theme,
                "Folder unavailable",
                "The mirror could not read this folder from the archived head.",
            );
        }
    };
    entries.sort_by(|left, right| {
        right
            .dir
            .cmp(&left.dir)
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
    });
    let root = git_repo_root(&record.source_name, &record.owner, &record.name);
    let rows: Vec<GitTreeRow> = entries
        .into_iter()
        .map(|entry| {
            let child = if path.is_empty() {
                entry.name.clone()
            } else {
                format!("{path}/{}", entry.name)
            };
            let href = format!(
                "{root}/{}/{}",
                if entry.dir { "tree" } else { "blob" },
                encode_git_path(&child)
            );
            GitTreeRow {
                name: entry.name,
                href,
                dir: entry.dir,
                size: if entry.dir {
                    String::new()
                } else {
                    fmt_bytes(entry.size)
                },
            }
        })
        .collect();
    let parent_href = Some(match git_parent_path(&path) {
        Some(parent) => format!("{root}/tree/{}", encode_git_path(parent)),
        None => root.clone(),
    });
    render(GitTreeTmpl {
        theme,
        nav: "git",
        source: record.source_name,
        owner: record.owner,
        repo: record.name,
        path,
        parent_href,
        entries: &rows,
    })
}

async fn git_blob(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
    Path((source, owner, repo, path)): Path<(String, String, String, String)>,
) -> Response {
    let path = path.trim_matches('/').to_string();
    if path.is_empty() {
        return not_found(theme, "File not found", "No file path was requested.");
    }
    let Some((app, record)) = find_repo(&state, &source, &owner, &repo).await else {
        return not_found(
            theme,
            "Repository not archived",
            "There is no snapshot for this repository in the archive.",
        );
    };
    let service = git_service(&app);
    let file = match service.read_file(&record.id, &path, 512 * 1024).await {
        Ok(file) => file,
        Err(err) => {
            tracing::warn!(error = %err, repo = %record.id, path, "git blob read failed");
            return not_found(
                theme,
                "File unavailable",
                "The mirror could not read this file from the archived head.",
            );
        }
    };
    let root = git_repo_root(&record.source_name, &record.owner, &record.name);
    let parent_href = match git_parent_path(&path) {
        Some(parent) => format!("{root}/tree/{}", encode_git_path(parent)),
        None => root.clone(),
    };
    let file_name = path.rsplit('/').next().unwrap_or(&path).to_string();
    render(GitBlobTmpl {
        theme,
        nav: "git",
        source: record.source_name,
        owner: record.owner,
        repo: record.name,
        path,
        file_name,
        parent_href,
        size: fmt_bytes(file.size),
        text: file.text,
        binary: file.binary,
        truncated: file.truncated,
    })
}

#[derive(Debug, Deserialize, Default)]
struct GitCommitsQuery {
    page: Option<i64>,
}

const COMMITS_PER_PAGE: i64 = 25;

fn upstream_base_url(upstream_url: &str) -> Option<url::Url> {
    let mut parsed = url::Url::parse(upstream_url.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.set_query(None);
    parsed.set_fragment(None);
    Some(parsed)
}

fn sanitized_upstream(upstream_url: &str) -> String {
    match upstream_base_url(upstream_url) {
        Some(parsed) => parsed
            .as_str()
            .trim_end_matches('/')
            .trim_end_matches(".git")
            .to_string(),
        None => upstream_url
            .trim()
            .trim_end_matches('/')
            .trim_end_matches(".git")
            .to_string(),
    }
}

fn upstream_pr_link(upstream_url: &str, number: i64) -> (String, String) {
    let Some(parsed) = upstream_base_url(upstream_url) else {
        return (String::new(), String::new());
    };
    let Some(host) = parsed.host_str().map(str::to_ascii_lowercase) else {
        return (String::new(), String::new());
    };
    let base = parsed
        .as_str()
        .trim_end_matches('/')
        .trim_end_matches(".git");
    let (path, provider) = if host.contains("github") {
        (format!("pull/{number}"), "GitHub")
    } else if host.contains("gitlab") {
        (format!("-/merge_requests/{number}"), "GitLab")
    } else if host.contains("gitea") || host.contains("codeberg") {
        (format!("pulls/{number}"), "Gitea")
    } else {
        (format!("pull/{number}"), "upstream")
    };
    (format!("{base}/{path}"), format!("Original on {provider}"))
}

async fn git_commits(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
    Path((source, owner, repo)): Path<(String, String, String)>,
    Query(query): Query<GitCommitsQuery>,
) -> Response {
    let requested_page = query.page.unwrap_or(1).max(1);
    let app = state.app();
    let Some((_, record)) = find_repo(&state, &source, &owner, &repo).await else {
        return not_found(
            theme,
            "Repository not archived",
            "There is no snapshot for this repository in the archive.",
        );
    };
    let snapshots = git_store::snapshots(&app.pool, &record.id)
        .await
        .unwrap_or_default();
    let head = snapshots
        .first()
        .map(|snapshot| snapshot.head_sha.clone())
        .or(record.last_commit_sha.clone())
        .unwrap_or_default();
    let bare = app.data_dir.join("git").join(format!("{}.git", record.id));
    let total = if head.is_empty() {
        0u32
    } else {
        browse::overview(&app.config.git.binary, &bare, &head)
            .await
            .map(|data| data.commit_count)
            .unwrap_or(0)
    };
    let total_pages = if total == 0 {
        0
    } else {
        (i64::from(total) + COMMITS_PER_PAGE - 1) / COMMITS_PER_PAGE
    };
    let page = if total_pages > 0 {
        requested_page.min(total_pages)
    } else {
        1
    };
    let commits = if head.is_empty() || total_pages == 0 {
        Vec::new()
    } else {
        let skip = (page - 1)
            .saturating_mul(COMMITS_PER_PAGE)
            .clamp(0, i64::from(u32::MAX)) as u32;
        browse::commit_log(
            &app.config.git.binary,
            &bare,
            &head,
            skip,
            COMMITS_PER_PAGE as u32,
        )
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|commit| GitCommitRowView {
            sha: short_sha(&commit.sha),
            href: format!(
                "/git/{}/{}/{}/commits/{}",
                record.source_name, record.owner, record.name, commit.sha
            ),
            message: commit.message,
            by: commit.author,
            date: commit.date,
        })
        .collect()
    };
    let root = format!(
        "/git/{}/{}/{}/commits",
        record.source_name, record.owner, record.name
    );
    let view = GitCommitsView {
        source: record.source_name,
        owner: record.owner,
        repo: record.name,
        commits,
        total,
        page,
        pages: total_pages,
        previous_href: if page > 1 {
            format!("{root}?page={}", page - 1)
        } else {
            String::new()
        },
        next_href: if page < total_pages {
            format!("{root}?page={}", page + 1)
        } else {
            String::new()
        },
    };
    render(LiveCommitsTmpl {
        theme,
        nav: "git",
        commits: &view,
    })
}

async fn git_commit(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
    Path((source, owner, repo, sha)): Path<(String, String, String, String)>,
) -> Response {
    let app = state.app();
    let Some((_, record)) = find_repo(&state, &source, &owner, &repo).await else {
        return not_found(
            theme,
            "Repository not archived",
            "There is no snapshot for this repository in the archive.",
        );
    };
    let bare = app.data_dir.join("git").join(format!("{}.git", record.id));
    let detail = match browse::commit_detail(&app.config.git.binary, &bare, &sha).await {
        Ok(detail) => detail,
        Err(localwayback_git::GitError::InvalidReference(_))
        | Err(localwayback_git::GitError::NotFound(_)) => {
            return not_found(
                theme,
                "Commit not archived",
                "That commit is not in the mirrored repository.",
            );
        }
        Err(err) => {
            tracing::error!(error = %err, repo = record.id, sha, "git commit read failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Commit could not be read from the archived mirror.\n",
            )
                .into_response();
        }
    };
    let view = GitCommitDetailView {
        source: record.source_name,
        owner: record.owner,
        repo: record.name,
        sha: detail.sha,
        message: detail.message,
        author: detail.author,
        date: detail.date,
        body: detail.body,
        stat: detail.stat,
    };
    render(LiveCommitTmpl {
        theme,
        nav: "git",
        commit: &view,
    })
}

async fn git_threads_page(
    state: &ContentState,
    theme: &'static str,
    source: &str,
    owner: &str,
    repo: &str,
    pull_request: bool,
) -> Response {
    let kind = if pull_request {
        "pull_request"
    } else {
        "issue"
    };
    let heading = if pull_request {
        "Pull requests"
    } else {
        "Issues"
    };
    let singular = if pull_request {
        "pull request"
    } else {
        "issue"
    };
    let app = state.app();
    let Some((_, record)) = find_repo(state, source, owner, repo).await else {
        return not_found(
            theme,
            "Repository not archived",
            "There is no snapshot for this repository in the archive.",
        );
    };
    let items = git_store::threads(&app.pool, &record.id, kind)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|thread| live_thread_row(&record, thread))
        .collect();
    let view = GitThreadListView {
        source: record.source_name,
        owner: record.owner,
        repo: record.name,
        heading: heading.to_string(),
        singular: singular.to_string(),
        items,
    };
    render(LiveThreadsTmpl {
        theme,
        nav: "git",
        list: &view,
    })
}

async fn git_issues(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
    Path((source, owner, repo)): Path<(String, String, String)>,
) -> Response {
    git_threads_page(&state, theme, &source, &owner, &repo, false).await
}

async fn git_pulls(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
    Path((source, owner, repo)): Path<(String, String, String)>,
) -> Response {
    git_threads_page(&state, theme, &source, &owner, &repo, true).await
}

fn raw_json_response(raw: String) -> Response {
    Response::builder()
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .body(Body::from(raw))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn git_thread_raw(
    state: &ContentState,
    theme: &'static str,
    source: &str,
    owner: &str,
    repo: &str,
    number: String,
    kind: &'static str,
) -> Response {
    let Some((app, record)) = find_repo(state, source, owner, repo).await else {
        return not_found(
            theme,
            "Repository not archived",
            "There is no snapshot for this repository in the archive.",
        );
    };
    let (heading, invalid, missing, no_payload) = if kind == "issue" {
        (
            "Issue not archived",
            "That issue number is not valid.",
            "That issue number is not in this snapshot.",
            "No raw provider JSON is stored for this issue.",
        )
    } else {
        (
            "Pull request not archived",
            "That pull request number is not valid.",
            "That pull request number is not in this snapshot.",
            "No raw provider JSON is stored for this pull request.",
        )
    };
    let Ok(number) = number.parse::<i64>() else {
        return not_found(theme, heading, invalid);
    };
    let Some(thread) = git_store::thread_by_number(&app.pool, &record.id, kind, number)
        .await
        .ok()
        .flatten()
    else {
        return not_found(theme, heading, missing);
    };
    match thread.raw_json {
        Some(raw) if !raw.trim().is_empty() => raw_json_response(raw),
        _ => not_found(theme, "Raw payload not stored", no_payload),
    }
}

async fn git_issue_raw(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
    Path((source, owner, repo, number)): Path<(String, String, String, String)>,
) -> Response {
    git_thread_raw(&state, theme, &source, &owner, &repo, number, "issue").await
}

async fn git_pull_raw(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
    Path((source, owner, repo, number)): Path<(String, String, String, String)>,
) -> Response {
    git_thread_raw(
        &state,
        theme,
        &source,
        &owner,
        &repo,
        number,
        "pull_request",
    )
    .await
}

async fn git_sync_now(
    app: Option<Extension<Arc<AppState>>>,
    Path((source, owner, name)): Path<(String, String, String)>,
) -> Response {
    let Some(Extension(app)) = app else {
        return git_error("The application state is not attached to this server.");
    };
    let reference = format!("{owner}/{name}");
    let Some(repo) =
        git_store::resolve_repo(&app.pool, Some(&source), Some(&owner), Some(&name), None)
            .await
            .ok()
            .flatten()
    else {
        return git_error(&format!("No repository is registered as {reference}."));
    };
    let Some(queue) = &app.jobs else {
        return Redirect::to(&format!(
            "/git?sync=unavailable&repo={}",
            urlencode(&reference)
        ))
        .into_response();
    };
    let payload = serde_json::json!({ "repo_id": repo.id });
    match queue.enqueue(GIT_REPO_SYNC, &payload, 100).await {
        Ok(_) => Redirect::to(&format!("/git?sync=queued&repo={}", urlencode(&reference)))
            .into_response(),
        Err(err) => Redirect::to(&format!(
            "/git?sync=failed&repo={}&detail={}",
            urlencode(&reference),
            urlencode(&err.to_string())
        ))
        .into_response(),
    }
}

async fn git_add(app: Option<Extension<Arc<AppState>>>, Form(form): Form<GitAddForm>) -> Response {
    let url = form.url.trim();
    if url.is_empty() {
        return git_error("A repository URL is required.");
    }
    if url.len() > 2048 {
        return git_error("That URL is too long (limit 2048 characters).");
    }
    let source = match form.source.trim() {
        "" => "default",
        source => source,
    };
    if !valid_git_source_name(source) {
        return git_error(
            "The source name may only use letters, digits, dots, underscores and hyphens (64 characters at most).",
        );
    }
    let Some(app) = app.map(|Extension(app)| app) else {
        return git_error("The application state is not attached to this server.");
    };
    match register_git_repo(&app, url, source).await {
        Ok(done) => {
            let state = if done.created { "created" } else { "exists" };
            let (queue, detail) = match &done.queue {
                GitQueueState::Queued => ("queued", String::new()),
                GitQueueState::Unavailable => ("unavailable", String::new()),
                GitQueueState::Failed(reason) => {
                    ("failed", format!("&detail={}", urlencode(reason)))
                }
            };
            Redirect::to(&format!(
                "/git?added={}/{}&state={state}&queue={queue}{detail}",
                urlencode(&done.owner),
                urlencode(&done.name)
            ))
            .into_response()
        }
        Err(message) => git_error(&format!("Could not register that repository: {message}")),
    }
}

#[derive(Template)]
#[template(path = "content/git_issue.html")]
struct LiveIssueTmpl<'a> {
    theme: &'static str,
    nav: &'static str,
    issue: &'a LiveIssue,
}

#[derive(Template)]
#[template(path = "content/git_pr.html")]
struct LivePullTmpl<'a> {
    theme: &'static str,
    nav: &'static str,
    pull: &'a LivePull,
}

const DAY: &[time::format_description::FormatItem<'static>] =
    time::macros::format_description!("[year]-[month]-[day]");
const MINUTE: &[time::format_description::FormatItem<'static>] =
    time::macros::format_description!("[year]-[month]-[day] [hour]:[minute]");
const HHMM: &[time::format_description::FormatItem<'static>] =
    time::macros::format_description!("[hour]:[minute]");

fn fmt_ms(stamp: Option<i64>, format: &[time::format_description::FormatItem<'static>]) -> String {
    stamp
        .and_then(|stamp| time::OffsetDateTime::from_unix_timestamp(stamp / 1000).ok())
        .and_then(|dt| dt.format(format).ok())
        .unwrap_or_default()
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(7).collect()
}

fn fmt_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn label_dot(_text: &str) -> String {
    "dot-git".to_string()
}

fn label_list(labels_json: &str) -> Vec<LiveLabel> {
    serde_json::from_str::<Vec<String>>(labels_json)
        .unwrap_or_default()
        .into_iter()
        .map(|text| LiveLabel {
            dot: label_dot(&text),
            text,
        })
        .collect()
}

/// Render Markdown to sanitised HTML. The result is wrapped in Askama's `Safe`
/// so the template does not escape it; ammonia removes scripts, event handlers,
/// javascript: URLs and relative links before that.
fn markdown_html(source: &str) -> Safe<String> {
    let source: String = source.chars().take(1_048_576).collect();
    if source.trim().is_empty() {
        return Safe(String::new());
    }
    let mut options = MdOptions::empty();
    options.insert(MdOptions::ENABLE_TABLES);
    options.insert(MdOptions::ENABLE_STRIKETHROUGH);
    options.insert(MdOptions::ENABLE_TASKLISTS);
    options.insert(MdOptions::ENABLE_FOOTNOTES);
    let parser = MdParser::new_ext(&source, options);
    let mut rendered = String::new();
    md_html::push_html(&mut rendered, parser);
    let cleaned = ammonia::Builder::default()
        .url_relative(ammonia::UrlRelative::Deny)
        // Relative README/media URLs have no archived target here. Removing the
        // tags avoids broken-image icons and never loads a live resource.
        .rm_tags(&["img", "picture", "source", "video", "audio"])
        .clean(&rendered)
        .to_string();
    Safe(cleaned)
}

fn wiki_href(source: &str, owner: &str, repo: &str, slug: &str) -> String {
    format!("/git/{source}/{owner}/{repo}/wiki/{slug}")
}

async fn find_repo(
    state: &ContentState,
    source: &str,
    owner: &str,
    repo: &str,
) -> Option<(Arc<AppState>, localwayback_git::GitRepoRecord)> {
    let app = state.app().clone();
    let source = git_store::source_by_name(&app.pool, source).await.ok()??;
    let record = git_store::repo_by_path(&app.pool, &source.id, owner, repo)
        .await
        .ok()??;
    Some((app, record))
}

fn live_thread_row(
    record: &localwayback_git::GitRepoRecord,
    thread: localwayback_git::GitThreadRecord,
) -> LiveThreadRow {
    let gone = thread.vanished_upstream != 0;
    let (kind, state_kind, state_label) = if gone {
        ("issue".to_string(), "warn", "vanished upstream")
    } else if thread.kind == "pull_request" {
        let raw: serde_json::Value = thread
            .raw_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or(serde_json::Value::Null);
        let merged = raw
            .get("pull_request")
            .and_then(|pull| pull.get("merged_at"))
            .is_some_and(|value| !value.is_null());
        if merged {
            ("merged".to_string(), "none", "merged")
        } else if thread.state.as_deref() == Some("closed") {
            ("issue-closed".to_string(), "none", "closed")
        } else {
            ("issue".to_string(), "ok", "open")
        }
    } else if thread.state.as_deref() == Some("closed") {
        ("issue-closed".to_string(), "none", "closed")
    } else {
        ("issue".to_string(), "ok", "open")
    };
    LiveThreadRow {
        kind,
        title: thread.title,
        number: format!("#{}", thread.number),
        labels: label_list(&thread.labels_json),
        by_line: format!(
            "{} by {}",
            if thread.kind == "pull_request" {
                "pull request"
            } else {
                "opened"
            },
            thread.author.unwrap_or_else(|| "unknown".to_string())
        ),
        state_kind: state_kind.to_string(),
        state_label: state_label.to_string(),
        comments: u32::try_from(thread.comment_count).unwrap_or(0),
        updated: fmt_ms(thread.updated_at_upstream, DAY),
        selected: false,
        gone,
        href: format!(
            "/git/{}/{}/{}/{}/{}",
            record.source_name,
            record.owner,
            record.name,
            if thread.kind == "pull_request" {
                "pulls"
            } else {
                "issues"
            },
            thread.number
        ),
    }
}

async fn git_repo_live(
    state: &ContentState,
    theme: &'static str,
    source: &str,
    owner: &str,
    repo: &str,
) -> Response {
    let Some((app, record)) = find_repo(state, source, owner, repo).await else {
        return not_found(
            theme,
            "Repository not archived",
            "There is no snapshot for this repository in the archive.",
        );
    };
    let snapshots = git_store::snapshots(&app.pool, &record.id)
        .await
        .unwrap_or_default();
    let latest = snapshots.first();
    let head = latest
        .map(|snapshot| snapshot.head_sha.clone())
        .or(record.last_commit_sha.clone())
        .unwrap_or_default();
    let refs: serde_json::Value = latest
        .and_then(|snapshot| serde_json::from_str(&snapshot.refs_json).ok())
        .unwrap_or(serde_json::Value::Null);
    let ref_count = refs.as_object().map(|map| map.len()).unwrap_or_default();
    let browse_data = if head.is_empty() {
        None
    } else {
        browse::overview(
            &app.config.git.binary,
            &app.data_dir.join("git").join(format!("{}.git", record.id)),
            &head,
        )
        .await
        .ok()
    };
    let tree = browse_data
        .as_ref()
        .map(|data| {
            data.tree
                .iter()
                .map(|entry| LiveTreeEntry {
                    name: entry.name.clone(),
                    dir: entry.dir,
                    message: entry.message.clone(),
                    date: entry.date.clone(),
                })
                .collect()
        })
        .unwrap_or_default();
    let commits = browse_data
        .as_ref()
        .map(|data| {
            data.commits
                .iter()
                .map(|commit| LiveCommitRow {
                    message: commit.message.clone(),
                    by: commit.author.clone(),
                    date: commit.date.clone(),
                    sha: short_sha(&commit.sha),
                })
                .collect()
        })
        .unwrap_or_default();
    let issues = git_store::count_threads(&app.pool, &record.id, "issue")
        .await
        .unwrap_or(0);
    let pulls = git_store::count_threads(&app.pool, &record.id, "pull_request")
        .await
        .unwrap_or(0);
    let releases = git_store::count_threads(&app.pool, &record.id, "release")
        .await
        .unwrap_or(0);
    let discussions = git_store::count_threads(&app.pool, &record.id, "discussion")
        .await
        .unwrap_or(0);
    let wiki = git_store::count_threads(&app.pool, &record.id, "wiki_page")
        .await
        .unwrap_or(0);
    let mut wiki_pages: Vec<LiveWikiNav> = git_store::threads(&app.pool, &record.id, "wiki_page")
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|thread| {
            let slug = thread
                .external_id
                .clone()
                .unwrap_or_else(|| wiki_slug(&thread.title));
            LiveWikiNav {
                name: thread.title,
                href: wiki_href(&record.source_name, &record.owner, &record.name, &slug),
                current: false,
            }
        })
        .collect();
    wiki_pages.sort_by(|left, right| {
        left.name
            .to_ascii_lowercase()
            .cmp(&right.name.to_ascii_lowercase())
    });
    let wiki_href = wiki_pages
        .first()
        .map(|page| page.href.clone())
        .unwrap_or_else(|| {
            format!(
                "/git/{}/{}/{}",
                record.source_name, record.owner, record.name
            )
        });
    let threads = git_store::all_threads(&app.pool, &record.id)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|thread| thread.kind == "issue" || thread.kind == "pull_request")
        .map(|thread| live_thread_row(&record, thread))
        .collect::<Vec<_>>();
    let mut replicas = Vec::new();
    let mut present_replicas = 0usize;
    if let Some(hash) = latest.and_then(|snapshot| snapshot.bundle_blob_hash.as_deref()) {
        for replica in replicas::list_for_blob(&app.pool, hash)
            .await
            .unwrap_or_default()
        {
            if replica.state == "present" {
                present_replicas += 1;
            }
            replicas.push(LiveReplica {
                tier: replica.tier,
                icon: "icon".to_string(),
                verified_at: fmt_ms(replica.verified_at, MINUTE),
            });
        }
    }
    let total_replicas = replicas.len();
    let (replica_kind, replica_label) = if total_replicas == 0 {
        ("none", "no bundle replicas".to_string())
    } else if present_replicas == total_replicas {
        (
            "ok",
            format!("{present_replicas} of {total_replicas} present"),
        )
    } else if present_replicas > 0 {
        (
            "warn",
            format!("{present_replicas} of {total_replicas} present"),
        )
    } else {
        ("bad", format!("0 of {total_replicas} present"))
    };
    let readme = browse_data
        .as_ref()
        .and_then(|data| data.readme.clone())
        .unwrap_or_default();
    let has_readme = !readme.trim().is_empty();
    let readme_html = markdown_html(&readme).0;
    let open_threads = u32::try_from(
        threads
            .iter()
            .filter(|thread| thread.state_label == "open")
            .count(),
    )
    .unwrap_or(0);
    let view = LiveGitRepo {
        source: record.source_name.clone(),
        owner: record.owner.clone(),
        repo: record.name.clone(),
        description: record.description.clone().unwrap_or_default(),
        upstream_url: sanitized_upstream(&record.upstream_url),
        language: "Code".to_string(),
        licence: record
            .license
            .clone()
            .unwrap_or_else(|| "not recorded".into()),
        stars: record
            .stars
            .map(|stars| format!("{stars} stars at capture"))
            .unwrap_or_else(|| "stars not recorded".into()),
        branches: format!("{ref_count} refs"),
        branch: record.default_branch.clone().unwrap_or_default(),
        replica_kind: replica_kind.to_string(),
        replica_label,
        snapshot_date: fmt_ms(latest.map(|snapshot| snapshot.taken_at), DAY),
        snapshot_time: fmt_ms(latest.map(|snapshot| snapshot.taken_at), HHMM),
        head: short_sha(&head),
        checked: fmt_ms(record.last_fetch_at, MINUTE),
        head_message: browse_data
            .as_ref()
            .map(|data| data.head_message.clone())
            .unwrap_or_default(),
        head_by: browse_data
            .as_ref()
            .map(|data| data.head_author.clone())
            .unwrap_or_default(),
        head_date: browse_data
            .as_ref()
            .map(|data| data.head_date.clone())
            .unwrap_or_default(),
        tabs: LiveTabs {
            commits: browse_data
                .as_ref()
                .map(|data| data.commit_count)
                .unwrap_or_default(),
            issues: u32::try_from(issues).unwrap_or(0),
            pulls: u32::try_from(pulls).unwrap_or(0),
            releases: u32::try_from(releases).unwrap_or(0),
            discussions: u32::try_from(discussions).unwrap_or(0),
            wiki: u32::try_from(wiki).unwrap_or(0),
        },
        snapshots: snapshots
            .iter()
            .enumerate()
            .map(|(index, snapshot)| LiveSnapshot {
                date: fmt_ms(Some(snapshot.taken_at), DAY),
                sha: short_sha(&snapshot.head_sha),
                size: fmt_bytes(u64::try_from(snapshot.size_bytes).unwrap_or(0)),
                selected: index == 0,
            })
            .collect(),
        tree,
        readme_html,
        has_readme,
        readme_note: String::new(),
        readme_issue: String::new(),
        threads,
        open_threads,
        commits,
        replicas,
        wiki_pages,
        wiki_href,
    };
    render(LiveGitRepoTmpl {
        theme,
        nav: "git",
        repo: &view,
    })
}

async fn git_issue_live(
    state: &ContentState,
    theme: &'static str,
    source: &str,
    owner: &str,
    repo: &str,
    number: &str,
) -> Response {
    let Some((app, record)) = find_repo(state, source, owner, repo).await else {
        return not_found(
            theme,
            "Repository not archived",
            "There is no snapshot for this repository in the archive.",
        );
    };
    let Ok(number) = number.parse::<i64>() else {
        return not_found(
            theme,
            "Issue not archived",
            "That issue number is not valid.",
        );
    };
    let Some(thread) = git_store::thread_by_number(&app.pool, &record.id, "issue", number)
        .await
        .ok()
        .flatten()
    else {
        return not_found(
            theme,
            "Issue not archived",
            "That issue number is not in this snapshot.",
        );
    };
    let events = git_store::thread_events(&app.pool, &thread.id)
        .await
        .unwrap_or_default();
    let attachments = git_store::thread_attachments(&app.pool, &thread.id)
        .await
        .unwrap_or_default();
    let latest = git_store::latest_snapshot(&app.pool, &record.id)
        .await
        .ok()
        .flatten();
    let mut participants: Vec<String> = Vec::new();
    for event in &events {
        if let Some(author) = &event.author
            && !participants.contains(author)
        {
            participants.push(author.clone());
        }
    }
    let mut view_events = Vec::new();
    for event in &events {
        if event.kind == "pull_meta" {
            continue;
        }
        let body = event.body_md.clone().unwrap_or_default();
        let event_attachments = attachments
            .iter()
            .filter(|attachment| attachment.event_id.as_deref() == Some(&event.id))
            .map(|attachment| LiveAttachment {
                name: attachment.filename.clone(),
                size: attachment
                    .size_bytes
                    .map(|size| fmt_bytes(u64::try_from(size).unwrap_or(0)))
                    .unwrap_or_default(),
                note: attachment
                    .skip_reason
                    .clone()
                    .unwrap_or_else(|| attachment.status.clone()),
                replicas: attachment.status.clone(),
            })
            .collect();
        view_events.push(LiveIssueEvent {
            kind: if event.kind == "body" {
                "comment".to_string()
            } else {
                event.kind.clone()
            },
            actor: event
                .author
                .clone()
                .unwrap_or_else(|| "unknown".to_string()),
            initial: event
                .author
                .as_deref()
                .unwrap_or("?")
                .chars()
                .next()
                .unwrap_or('?')
                .to_uppercase()
                .to_string(),
            when: fmt_ms(event.created_at_upstream, MINUTE),
            body,
            role_text: if event.kind == "body" {
                "author".to_string()
            } else {
                String::new()
            },
            role_dot: "dot-git".to_string(),
            labels: Vec::new(),
            sha: String::new(),
            link_title: String::new(),
            link_href: String::new(),
            attachments: event_attachments,
        });
    }
    let view = LiveIssue {
        source: record.source_name.clone(),
        owner: record.owner.clone(),
        repo: record.name.clone(),
        number: u32::try_from(thread.number).unwrap_or(0),
        title: thread.title.clone(),
        state_kind: if thread.vanished_upstream != 0 {
            "warn".into()
        } else if thread.state.as_deref() == Some("closed") {
            "none".into()
        } else {
            "ok".into()
        },
        state_label: if thread.vanished_upstream != 0 {
            "vanished upstream".into()
        } else {
            thread.state.clone().unwrap_or_else(|| "unknown".into())
        },
        opened_by: thread.author.clone().unwrap_or_default(),
        opened_on: fmt_ms(thread.created_at_upstream, DAY),
        closed_on: fmt_ms(thread.closed_at_upstream, DAY),
        comment_count: u32::try_from(thread.comment_count).unwrap_or(0),
        snapshot_date: fmt_ms(Some(thread.snapshot_at), DAY),
        snapshot_time: fmt_ms(Some(thread.snapshot_at), HHMM),
        snapshot_sha: latest
            .as_ref()
            .map(|snapshot| short_sha(&snapshot.head_sha))
            .unwrap_or_default(),
        upstream: format!(
            "{}/issues/{}",
            sanitized_upstream(&record.upstream_url),
            thread.number
        ),
        events: view_events,
        attachments: attachments
            .iter()
            .map(|attachment| LiveAttachment {
                name: attachment.filename.clone(),
                size: attachment
                    .size_bytes
                    .map(|size| fmt_bytes(u64::try_from(size).unwrap_or(0)))
                    .unwrap_or_default(),
                note: attachment
                    .skip_reason
                    .clone()
                    .unwrap_or_else(|| attachment.status.clone()),
                replicas: attachment.status.clone(),
            })
            .collect(),
        participants,
        milestone: thread.milestone.clone().unwrap_or_default(),
        linked_number: String::new(),
        linked_sha: String::new(),
        event_count: u32::try_from(events.len()).unwrap_or(0),
        raw_href: thread
            .raw_json
            .as_deref()
            .filter(|raw| !raw.trim().is_empty())
            .map(|_| {
                format!(
                    "/git/{}/{}/{}/issues/{}/raw",
                    record.source_name, record.owner, record.name, thread.number
                )
            })
            .unwrap_or_default(),
    };
    render(LiveIssueTmpl {
        theme,
        nav: "git",
        issue: &view,
    })
}

async fn git_pull_live(
    state: &ContentState,
    theme: &'static str,
    source: &str,
    owner: &str,
    repo: &str,
    number: &str,
) -> Response {
    let Some((app, record)) = find_repo(state, source, owner, repo).await else {
        return not_found(
            theme,
            "Repository not archived",
            "There is no snapshot for this repository in the archive.",
        );
    };
    let Ok(number) = number.parse::<i64>() else {
        return not_found(
            theme,
            "Pull request not archived",
            "That pull request number is not valid.",
        );
    };
    let Some(thread) = git_store::thread_by_number(&app.pool, &record.id, "pull_request", number)
        .await
        .ok()
        .flatten()
    else {
        return not_found(
            theme,
            "Pull request not archived",
            "That pull request number is not in this snapshot.",
        );
    };
    let events = git_store::thread_events(&app.pool, &thread.id)
        .await
        .unwrap_or_default();
    let meta: serde_json::Value = events
        .iter()
        .find(|event| event.kind == "pull_meta")
        .and_then(|event| event.meta_json.as_deref())
        .and_then(|meta| serde_json::from_str(meta).ok())
        .unwrap_or(serde_json::Value::Null);
    let pull = meta.get("pull_request").cloned().unwrap_or_default();
    let branch = pull
        .get("head")
        .and_then(|head| head.get("ref"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let head_sha = pull
        .get("head")
        .and_then(|head| head.get("sha"))
        .and_then(serde_json::Value::as_str)
        .map(short_sha)
        .unwrap_or_default();
    let base_sha = pull
        .get("base")
        .and_then(|base| base.get("sha"))
        .and_then(serde_json::Value::as_str)
        .map(short_sha)
        .unwrap_or_default();
    let merged_at = pull
        .get("merged_at")
        .and_then(serde_json::Value::as_str)
        .map(|value| format!(" {} UTC", value.replace('T', " ").replace('Z', "")));
    let mut view_events = Vec::new();
    for event in &events {
        if event.kind == "pull_meta" {
            continue;
        }
        view_events.push(LivePrEvent {
            kind: "comment".to_string(),
            actor: event
                .author
                .clone()
                .unwrap_or_else(|| "unknown".to_string()),
            initial: event
                .author
                .as_deref()
                .unwrap_or("?")
                .chars()
                .next()
                .unwrap_or('?')
                .to_uppercase()
                .to_string(),
            when: fmt_ms(event.created_at_upstream, MINUTE),
            body: event.body_md.clone().unwrap_or_default(),
            status_kind: String::new(),
            status_label: String::new(),
            attach_name: String::new(),
            attach_size: String::new(),
        });
    }
    let (upstream, upstream_label) = upstream_pr_link(&record.upstream_url, thread.number);
    let view = LivePull {
        source: record.source_name.clone(),
        owner: record.owner.clone(),
        repo: record.name.clone(),
        number: u32::try_from(thread.number).unwrap_or(0),
        title: thread.title.clone(),
        state_kind: if thread.vanished_upstream != 0 {
            "warn".into()
        } else if merged_at.is_some() {
            "ok".into()
        } else if thread.state.as_deref() == Some("closed") {
            "none".into()
        } else {
            "ok".into()
        },
        state_label: if thread.vanished_upstream != 0 {
            "vanished upstream".into()
        } else if merged_at.is_some() {
            "merged".into()
        } else {
            thread.state.clone().unwrap_or_else(|| "unknown".into())
        },
        author: thread.author.clone().unwrap_or_default(),
        opened: fmt_ms(thread.created_at_upstream, DAY),
        merged: merged_at.unwrap_or_default(),
        branch,
        snapshot_date: fmt_ms(Some(thread.snapshot_at), DAY),
        base_sha,
        head_sha,
        events: view_events,
        checks: Vec::new(),
        files: Vec::new(),
        labels: label_list(&thread.labels_json),
        people: thread
            .author
            .clone()
            .map(|author| LivePerson {
                role: "author".to_string(),
                name: author,
            })
            .into_iter()
            .collect(),
        refs: Vec::new(),
        raw_href: thread
            .raw_json
            .as_deref()
            .filter(|raw| !raw.trim().is_empty())
            .map(|_| {
                format!(
                    "/git/{}/{}/{}/pulls/{}/raw",
                    record.source_name, record.owner, record.name, thread.number
                )
            })
            .unwrap_or_default(),
        upstream,
        upstream_label,
    };
    render(LivePullTmpl {
        theme,
        nav: "git",
        pull: &view,
    })
}

async fn git_releases_live(
    state: &ContentState,
    theme: &'static str,
    source: &str,
    owner: &str,
    repo: &str,
) -> Response {
    let Some((app, record)) = find_repo(state, source, owner, repo).await else {
        return not_found(
            theme,
            "Repository not archived",
            "There is no snapshot for this repository in the archive.",
        );
    };
    let rows = git_store::threads(&app.pool, &record.id, "release")
        .await
        .unwrap_or_default();
    let mut items = Vec::new();
    for thread in rows {
        let raw: serde_json::Value = thread
            .raw_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or(serde_json::Value::Null);
        let tag = raw
            .get("tag_name")
            .and_then(serde_json::Value::as_str)
            .filter(|tag| !tag.is_empty())
            .unwrap_or(&thread.title)
            .to_string();
        let (state_kind, state_label) = if thread.vanished_upstream != 0 {
            ("warn", "vanished upstream".to_string())
        } else {
            match thread.state.as_deref() {
                Some("draft") => ("warn", "draft".to_string()),
                Some("prerelease") => ("warn", "prerelease".to_string()),
                Some("published") => ("ok", "published".to_string()),
                Some(other) => ("none", other.to_string()),
                None => ("none", "unknown".to_string()),
            }
        };
        let mut assets = Vec::new();
        for attachment in git_store::thread_attachments(&app.pool, &thread.id)
            .await
            .unwrap_or_default()
        {
            let (asset_kind, asset_label) = match attachment.status.as_str() {
                "archived" => ("ok", "archived".to_string()),
                "failed" => ("warn", "failed".to_string()),
                other => ("warn", other.to_string()),
            };
            let href = if attachment.status == "archived" {
                format!(
                    "/git/{}/{}/{}/attachments/{}",
                    record.source_name, record.owner, record.name, attachment.id
                )
            } else {
                String::new()
            };
            assets.push(LiveReleaseAsset {
                name: attachment.filename,
                size: attachment
                    .size_bytes
                    .map(|size| fmt_bytes(u64::try_from(size).unwrap_or(0)))
                    .unwrap_or_default(),
                state_kind: asset_kind.to_string(),
                state_label: asset_label,
                note: attachment.skip_reason.unwrap_or_default(),
                href,
            });
        }
        let published = fmt_ms(
            thread.updated_at_upstream.or(thread.created_at_upstream),
            DAY,
        );
        let asset_count = assets.len();
        items.push(LiveRelease {
            tag,
            name: thread.title,
            published: published.clone(),
            author: thread
                .author
                .clone()
                .unwrap_or_else(|| "unknown".to_string()),
            state_kind: state_kind.to_string(),
            state_label,
            body: markdown_html(thread.body_md.as_deref().unwrap_or_default()),
            assets,
            footer: format!(
                "Published {published} · snapshot {} · {asset_count} asset(s)",
                fmt_ms(Some(thread.snapshot_at), DAY)
            ),
        });
    }
    let view = LiveReleases {
        source: record.source_name,
        owner: record.owner,
        repo: record.name,
        items,
    };
    render(LiveReleasesTmpl {
        theme,
        nav: "git",
        releases: &view,
    })
}

fn discussions_note(state: &localwayback_git::model::GitSyncState, rows: usize) -> String {
    match state.last_status.as_deref() {
        None if rows == 0 => "Discussions have not been synced for this repository.".to_string(),
        Some("disabled") => {
            "Discussion archival is off for this source. Set include_discussions in the \
             source options, or run localwayback git sync --discussions."
                .to_string()
        }
        Some("skipped") => format!(
            "The last discussion sync was skipped: {}",
            state.last_error.as_deref().unwrap_or("no reason recorded")
        ),
        Some("not_found") => format!(
            "The last discussion sync found no repository: {}",
            state.last_error.as_deref().unwrap_or("no reason recorded")
        ),
        Some("truncated") => {
            "The last discussion sync stopped at the page limit; later pages are not archived."
                .to_string()
        }
        _ if rows == 0 => "No discussions were archived for this repository.".to_string(),
        _ => String::new(),
    }
}

async fn git_discussions_live(
    state: &ContentState,
    theme: &'static str,
    source: &str,
    owner: &str,
    repo: &str,
) -> Response {
    let Some((app, record)) = find_repo(state, source, owner, repo).await else {
        return not_found(
            theme,
            "Repository not archived",
            "There is no snapshot for this repository in the archive.",
        );
    };
    let rows = git_store::threads(&app.pool, &record.id, "discussion")
        .await
        .unwrap_or_default();
    let sync = git_store::sync_state(&app.pool, &record.id, "discussions")
        .await
        .unwrap_or_default();
    let note = discussions_note(&sync, rows.len());
    let items = rows
        .into_iter()
        .map(|thread| {
            let gone = thread.vanished_upstream != 0;
            let (state_kind, state_label) = if gone {
                ("warn", "vanished upstream".to_string())
            } else if thread.state.as_deref() == Some("closed") {
                ("none", "closed".to_string())
            } else {
                ("ok", "open".to_string())
            };
            LiveDiscussionRow {
                number: thread.number,
                category: label_list(&thread.labels_json)
                    .into_iter()
                    .next()
                    .map(|label| label.text)
                    .unwrap_or_default(),
                by_line: format!(
                    "started by {}",
                    thread.author.unwrap_or_else(|| "unknown".to_string())
                ),
                state_kind: state_kind.to_string(),
                state_label,
                comments: u32::try_from(thread.comment_count).unwrap_or(0),
                updated: fmt_ms(thread.updated_at_upstream, DAY),
                gone,
                href: format!(
                    "/git/{}/{}/{}/discussions/{}",
                    record.source_name, record.owner, record.name, thread.number
                ),
                title: thread.title,
            }
        })
        .collect();
    let view = LiveDiscussions {
        source: record.source_name,
        owner: record.owner,
        repo: record.name,
        items,
        note,
    };
    render(LiveDiscussionsTmpl {
        theme,
        nav: "git",
        discussions: &view,
    })
}

async fn git_discussion_live(
    state: &ContentState,
    theme: &'static str,
    source: &str,
    owner: &str,
    repo: &str,
    number: &str,
) -> Response {
    let Some((app, record)) = find_repo(state, source, owner, repo).await else {
        return not_found(
            theme,
            "Repository not archived",
            "There is no snapshot for this repository in the archive.",
        );
    };
    let Ok(number) = number.parse::<i64>() else {
        return not_found(
            theme,
            "Discussion not archived",
            "That discussion number is not valid.",
        );
    };
    let Some(thread) = git_store::thread_by_number(&app.pool, &record.id, "discussion", number)
        .await
        .ok()
        .flatten()
    else {
        return not_found(
            theme,
            "Discussion not archived",
            "That discussion number is not in this snapshot.",
        );
    };
    let events = git_store::thread_events(&app.pool, &thread.id)
        .await
        .unwrap_or_default();
    let stored_comments = events
        .iter()
        .filter(|event| event.kind == "comment")
        .count();
    let view_events = events
        .iter()
        .map(|event| LiveDiscussionComment {
            actor: event
                .author
                .clone()
                .unwrap_or_else(|| "unknown".to_string()),
            initial: event
                .author
                .as_deref()
                .unwrap_or("?")
                .chars()
                .next()
                .unwrap_or('?')
                .to_uppercase()
                .to_string(),
            when: fmt_ms(event.created_at_upstream, MINUTE),
            body: markdown_html(event.body_md.as_deref().unwrap_or_default()),
            is_opening_post: event.kind == "body",
        })
        .collect();
    let gone = thread.vanished_upstream != 0;
    let (state_kind, state_label) = if gone {
        ("warn", "vanished upstream".to_string())
    } else if thread.state.as_deref() == Some("closed") {
        ("none", "closed".to_string())
    } else {
        ("ok", "open".to_string())
    };
    let view = LiveDiscussion {
        source: record.source_name.clone(),
        owner: record.owner.clone(),
        repo: record.name.clone(),
        number: thread.number,
        category: label_list(&thread.labels_json)
            .into_iter()
            .next()
            .map(|label| label.text)
            .unwrap_or_default(),
        state_kind: state_kind.to_string(),
        state_label,
        author: thread.author.clone().unwrap_or_default(),
        opened_on: fmt_ms(thread.created_at_upstream, DAY),
        comment_count: u32::try_from(thread.comment_count).unwrap_or(0),
        stored_comments: u32::try_from(stored_comments).unwrap_or(0),
        snapshot_date: fmt_ms(Some(thread.snapshot_at), DAY),
        snapshot_time: fmt_ms(Some(thread.snapshot_at), HHMM),
        upstream: format!(
            "{}/discussions/{}",
            sanitized_upstream(&record.upstream_url),
            thread.number
        ),
        events: view_events,
        title: thread.title,
    };
    render(LiveDiscussionTmpl {
        theme,
        nav: "git",
        discussion: &view,
    })
}

async fn git_wiki_live(
    state: &ContentState,
    theme: &'static str,
    source: &str,
    owner: &str,
    repo: &str,
    page: &str,
) -> Response {
    let Some((app, record)) = find_repo(state, source, owner, repo).await else {
        return not_found(
            theme,
            "Repository not archived",
            "There is no snapshot for this repository in the archive.",
        );
    };
    let slug = wiki_slug(page);
    let thread = git_store::wiki_page_by_slug(&app.pool, &record.id, &slug)
        .await
        .ok()
        .flatten();
    let Some(thread) = thread else {
        return not_found(
            theme,
            "Wiki page not archived",
            "That wiki page is not in this snapshot.",
        );
    };
    let mut pages: Vec<LiveWikiNav> = git_store::threads(&app.pool, &record.id, "wiki_page")
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|item| {
            let item_slug = item
                .external_id
                .clone()
                .unwrap_or_else(|| wiki_slug(&item.title));
            LiveWikiNav {
                name: item.title,
                href: wiki_href(&record.source_name, &record.owner, &record.name, &item_slug),
                current: item.id == thread.id,
            }
        })
        .collect();
    pages.sort_by(|left, right| {
        left.name
            .to_ascii_lowercase()
            .cmp(&right.name.to_ascii_lowercase())
    });
    let view = LiveWikiPage {
        source: record.source_name.clone(),
        owner: record.owner.clone(),
        repo: record.name.clone(),
        title: thread.title,
        body: markdown_html(thread.body_md.as_deref().unwrap_or_default()),
        snapshot: fmt_ms(Some(thread.snapshot_at), MINUTE),
        wiki_url: localwayback_git::wiki_upstream_url(&sanitized_upstream(&record.upstream_url)),
        page_count: u32::try_from(pages.len()).unwrap_or(0),
        pages,
    };
    render(LiveWikiTmpl {
        theme,
        nav: "git",
        wiki: &view,
    })
}

/// Upstream attachment names are untrusted: keep printable ASCII, drop path
/// separators, quotes and control characters so the header cannot be broken.
fn attachment_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | ' ' | '(' | ')') {
                ch
            } else {
                '_'
            }
        })
        .take(120)
        .collect();
    let cleaned = cleaned.trim_matches(|ch: char| ch == '.' || ch == ' ');
    if cleaned.is_empty() {
        "attachment".to_string()
    } else {
        cleaned.to_string()
    }
}

async fn git_attachment(
    State(state): State<Arc<ContentState>>,
    Path((source, owner, repo, id)): Path<(String, String, String, String)>,
) -> Response {
    let Some((app, record)) = find_repo(&state, &source, &owner, &repo).await else {
        return not_found("light", "Repository not archived", "Repository not found.");
    };
    if !git_store::attachment_in_repo(&app.pool, &id, &record.id)
        .await
        .unwrap_or(false)
    {
        return not_found("light", "Attachment not archived", "Attachment not found.");
    }
    let attachment = git_store::attachment_by_id(&app.pool, &id)
        .await
        .ok()
        .flatten();
    let Some(attachment) = attachment else {
        return not_found("light", "Attachment not archived", "Attachment not found.");
    };
    let Some(hash) = attachment.blob_hash else {
        return not_found(
            "light",
            "Attachment not archived",
            "This attachment was skipped or failed to download.",
        );
    };
    match app.router.get(&hash, None).await {
        Ok(reader) => {
            let body = Body::from_stream(ReaderStream::new(reader));
            Response::builder()
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(
                    header::CONTENT_DISPOSITION,
                    format!(
                        "attachment; filename=\"{}\"",
                        attachment_filename(&attachment.filename)
                    ),
                )
                .body(body)
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(_) => not_found(
            "light",
            "Attachment not archived",
            "No readable replica is available.",
        ),
    }
}

// ---------------------------------------------------------------- git screens

async fn git_repo(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
    Path((source, owner, repo)): Path<(String, String, String)>,
) -> Response {
    git_repo_live(&state, theme, &source, &owner, &repo).await
}

async fn git_issue(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
    Path((source, owner, repo, number)): Path<(String, String, String, String)>,
) -> Response {
    git_issue_live(&state, theme, &source, &owner, &repo, &number).await
}

async fn git_pull(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
    Path((source, owner, repo, number)): Path<(String, String, String, String)>,
) -> Response {
    git_pull_live(&state, theme, &source, &owner, &repo, &number).await
}

async fn git_releases(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
    Path((source, owner, repo)): Path<(String, String, String)>,
) -> Response {
    git_releases_live(&state, theme, &source, &owner, &repo).await
}

async fn git_discussions(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
    Path((source, owner, repo)): Path<(String, String, String)>,
) -> Response {
    git_discussions_live(&state, theme, &source, &owner, &repo).await
}

async fn git_discussion(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
    Path((source, owner, repo, number)): Path<(String, String, String, String)>,
) -> Response {
    git_discussion_live(&state, theme, &source, &owner, &repo, &number).await
}

async fn git_wiki(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
    Path((source, owner, repo, page)): Path<(String, String, String, String)>,
) -> Response {
    git_wiki_live(&state, theme, &source, &owner, &repo, &page).await
}

// ---------------------------------------------------------- export and ingest

#[derive(Debug, Clone, Default)]
struct CaptureView {
    display: String,
    url: String,
    href: String,
    status: String,
    status_css: String,
    mime: String,
    mime_short: String,
    origin: String,
    origin_css: String,
    payload: bool,
    digest: String,
    host: String,
    path: String,
    letter: String,
    thumb: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct YearView {
    year: String,
    aria_label: String,
    href: String,
    height_class: String,
    selected: bool,
}

#[derive(Debug, Clone, Default)]
struct StatusChip {
    label: String,
    href: String,
    active: bool,
}

#[derive(Debug, Clone, Default)]
struct CalCell {
    blank: bool,
    day: String,
    count: i64,
    count_label: String,
    aria_label: String,
    href: String,
    intensity: u8,
    selected: bool,
}

#[derive(Debug, Clone, Default)]
struct CalMonth {
    name: String,
    total_label: String,
    cells: Vec<CalCell>,
}

#[derive(Debug, Clone, Default)]
struct CalendarView {
    year: String,
    total: i64,
    months: Vec<CalMonth>,
    prev_href: Option<String>,
    prev_label: String,
    next_href: Option<String>,
    next_label: String,
}

#[derive(Debug, Clone, Default)]
struct DayView {
    day: String,
    label: String,
    captures: Vec<CaptureView>,
}

#[derive(Debug, Clone, Default)]
struct SiteRowView {
    host: String,
    href: String,
    captures: String,
    urls: String,
    first: String,
    last: String,
}

#[derive(Debug, Clone, Default)]
struct SiteCrumb {
    label: String,
    href: String,
    current: bool,
}

#[derive(Debug, Clone, Default)]
struct SiteUrlView {
    original_url: String,
    href: String,
    captures: String,
    first: String,
    last: String,
    last_status: String,
    status_css: String,
}

#[derive(Debug, Clone, Default)]
struct SiteView {
    query: String,
    title: String,
    host: String,
    breadcrumbs: Vec<SiteCrumb>,
    urls: Vec<SiteUrlView>,
    total: i64,
    total_label: String,
    page: u32,
    pages: u32,
    prev_href: Option<String>,
    next_href: Option<String>,
    status_chips: Vec<StatusChip>,
    error: Option<String>,
}

#[derive(Template)]
#[template(path = "reader/wayback_site.html")]
struct WaybackSiteTmpl {
    theme: &'static str,
    nav: &'static str,
    view: SiteView,
}

#[derive(Debug, Clone, Default)]
struct WebView {
    target: String,
    count: i64,
    total_count: i64,
    payload_count: i64,
    without_payload_count: i64,
    summary: String,
    latest_href: Option<String>,
    captures: Vec<CaptureView>,
    years: Vec<YearView>,
    recent: Vec<CaptureView>,
    error: Option<String>,
    status_chips: Vec<StatusChip>,
    calendar: Option<CalendarView>,
    day: Option<DayView>,
    sites: Vec<SiteRowView>,
    site_total: i64,
    site_total_label: String,
    site_page: u32,
    site_pages: u32,
    sites_prev_href: Option<String>,
    sites_next_href: Option<String>,
    timemap_href: String,
    timegate_href: String,
}

fn status_css(status: Option<i64>) -> String {
    match status {
        Some(200..=299) => "s-ok".to_string(),
        Some(300..=399) => "s-warn".to_string(),
        Some(400..) => "s-bad".to_string(),
        _ => "s-none".to_string(),
    }
}

fn split_url_parts(url: &str) -> (String, String) {
    match Url::parse(url) {
        Ok(parsed) => {
            let host = match (parsed.host_str(), parsed.port()) {
                (Some(host), Some(port)) => format!("{host}:{port}"),
                (Some(host), None) => host.to_string(),
                _ => String::new(),
            };
            let mut path = parsed.path().to_string();
            if path.is_empty() {
                path.push('/');
            }
            if let Some(query) = parsed.query() {
                path.push('?');
                path.push_str(query);
            }
            (host, path)
        }
        Err(_) => (String::new(), url.to_string()),
    }
}

fn capture_view(record: &ia_repo::CaptureRecord) -> CaptureView {
    let (host, path) = split_url_parts(&record.original_url);
    let letter = host
        .chars()
        .find(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_uppercase().to_string())
        .unwrap_or_else(|| "·".to_string());
    let mime = record.mime.clone().unwrap_or_else(|| "—".to_string());
    CaptureView {
        display: record.display_timestamp(),
        url: record.original_url.clone(),
        href: ia_replay::replay_path(&record.timestamp_14, &record.original_url),
        status: record
            .status
            .map(|status| status.to_string())
            .unwrap_or_else(|| "—".to_string()),
        status_css: status_css(record.status),
        mime_short: short_mime(&mime),
        mime,
        origin: crate::view::capture_origin_label(&record.origin),
        origin_css: capture_origin_css(&record.origin),
        payload: *record.payload_present || record.warc_blob_hash.is_some(),
        digest: record
            .digest
            .clone()
            .filter(|digest| !digest.trim().is_empty())
            .unwrap_or_else(|| "—".to_string()),
        host,
        path,
        letter,
        thumb: localwayback_ia::capture_thumb_url(record),
    }
}

fn short_mime(mime: &str) -> String {
    let essence = mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match essence.as_str() {
        "" | "—" => "—".to_string(),
        "text/html" | "application/xhtml+xml" => "html".to_string(),
        "text/plain" => "text".to_string(),
        "text/css" => "css".to_string(),
        "text/javascript" | "application/javascript" | "application/x-javascript" => {
            "js".to_string()
        }
        "application/json" => "json".to_string(),
        "application/xml" | "text/xml" => "xml".to_string(),
        "application/pdf" => "pdf".to_string(),
        other => other
            .strip_prefix("text/")
            .map(str::to_string)
            .unwrap_or_else(|| other.to_string()),
    }
}

fn capture_origin_css(origin: &str) -> String {
    match origin {
        "ia_wayback" => "o-ia-wayback".to_string(),
        "ia_cdx" | "ia_item" => "o-ia-item".to_string(),
        "crawl" | "live_crawl" => "o-crawl".to_string(),
        "warc_import" | "local_warc" => "o-warc".to_string(),
        "upload" | "folder_import" => "o-upload".to_string(),
        "git" => "o-git".to_string(),
        "torrent" => "o-torrent".to_string(),
        _ => "o-ia-item".to_string(),
    }
}

fn format_capture_day(timestamp_14: &str) -> String {
    if timestamp_14.len() < 8 {
        return timestamp_14.to_string();
    }
    let year = &timestamp_14[0..4];
    let month: usize = timestamp_14[4..6].parse().unwrap_or(0);
    let day: u8 = timestamp_14[6..8].parse().unwrap_or(0);
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    match MONTHS.get(month.wrapping_sub(1)) {
        Some(name) if day > 0 => format!("{day} {name} {year}"),
        _ => format!(
            "{}-{}-{}",
            &timestamp_14[0..4],
            &timestamp_14[4..6],
            &timestamp_14[6..8]
        ),
    }
}

fn capture_span_summary(
    total: i64,
    without_payload: i64,
    first: Option<&str>,
    last: Option<&str>,
) -> String {
    if total <= 0 {
        return "No captures yet".to_string();
    }
    let count = if total == 1 {
        "1 capture".to_string()
    } else {
        format!("{} captures", crate::view::format_count(total))
    };
    let first = first.map(format_capture_day);
    let last = last.map(format_capture_day);
    let span = match (first, last) {
        (Some(first), Some(last)) if first == last => format!(" on {first}"),
        (Some(first), Some(last)) => format!(" between {first} and {last}"),
        (Some(first), None) => format!(" on {first}"),
        _ => String::new(),
    };
    let missing = if without_payload > 0 {
        format!(", {without_payload} without stored copy")
    } else {
        String::new()
    };
    format!("{count}{span}{missing}")
}

#[derive(Debug, Deserialize, Default)]
struct WebQuery {
    url: Option<String>,
    /// Alias for `url` used by the Wayback search box.
    q: Option<String>,
    /// Site/prefix query on `/web/site`.
    site: Option<String>,
    /// `2xx`, `3xx` or `4xx-5xx`.
    status: Option<String>,
    /// `YYYY` for the URL calendar.
    year: Option<String>,
    /// `YYYYMMDD` for one day's captures.
    day: Option<String>,
    /// 1-based page number for the Sites listing.
    page: Option<String>,
    /// `backfill`, `capture` or `watch`: set by the action redirects.
    queued: Option<String>,
    /// `started`, `active` or `blocked` (capture and watch only).
    state: Option<String>,
    /// `hourly`, `daily` or `weekly` (watch only).
    schedule: Option<String>,
    error: Option<String>,
    /// `queued`, `exists`, `unavailable`, `unsynced` or `error`: what the
    /// automatic git mirror of a repository URL did.
    git: Option<String>,
    /// `owner/name` of the repository for `git=queued`.
    repo: Option<String>,
    /// Reason for `git=error` and `git=unsynced`.
    detail: Option<String>,
}

const SITE_PAGE_SIZE: i64 = 24;
const RECENT_LIMIT: i64 = 24;
const LANDING_CACHE_TTL: Duration = Duration::from_secs(10);

struct LandingSnapshot {
    sites: Vec<ia_repo::SiteSummary>,
    total_captures: i64,
    payload_captures: i64,
}

struct LandingCacheEntry {
    snapshot: Arc<LandingSnapshot>,
    fetched_at: Instant,
}

static LANDING_CACHE: OnceLock<Mutex<HashMap<u64, LandingCacheEntry>>> = OnceLock::new();

fn landing_cache_key(database_url: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    database_url.hash(&mut hasher);
    hasher.finish()
}

async fn landing_snapshot(
    app: &Arc<AppState>,
) -> std::result::Result<Arc<LandingSnapshot>, String> {
    let key = landing_cache_key(&app.config.database.url);
    let cache = LANDING_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(entry) = guard.get(&key)
        && entry.fetched_at.elapsed() < LANDING_CACHE_TTL
    {
        return Ok(entry.snapshot.clone());
    }
    let sites = ia_repo::list_all_sites(&app.pool)
        .await
        .map_err(|err| err.to_string())?;
    let total_captures = ia_repo::count(&app.pool)
        .await
        .map_err(|err| err.to_string())?;
    let payload_captures = ia_repo::count_with_payload(&app.pool)
        .await
        .map_err(|err| err.to_string())?;
    let snapshot = Arc::new(LandingSnapshot {
        sites,
        total_captures,
        payload_captures,
    });
    if let Ok(mut guard) = cache.lock() {
        guard.insert(
            key,
            LandingCacheEntry {
                snapshot: snapshot.clone(),
                fetched_at: Instant::now(),
            },
        );
    }
    Ok(snapshot)
}

fn non_empty(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|value| !value.is_empty())
}

fn parse_page(raw: Option<&str>) -> std::result::Result<u32, &'static str> {
    let Some(raw) = non_empty(raw) else {
        return Ok(1);
    };
    match raw.parse::<u32>() {
        Ok(page) if page > 0 => Ok(page),
        _ => Err("page must be a positive integer"),
    }
}

fn parse_status(
    raw: Option<&str>,
) -> std::result::Result<Option<ia_repo::StatusBand>, &'static str> {
    let Some(raw) = non_empty(raw) else {
        return Ok(None);
    };
    ia_repo::StatusBand::parse(raw)
        .map(Some)
        .ok_or("status must be 2xx, 3xx or 4xx-5xx")
}

fn parse_year(raw: Option<&str>) -> std::result::Result<Option<String>, &'static str> {
    let Some(year) = non_empty(raw) else {
        return Ok(None);
    };
    if year.len() != 4 || !year.chars().all(|ch| ch.is_ascii_digit()) {
        return Err("year must be four digits");
    }
    let value: i32 = year.parse().map_err(|_| "year must be four digits")?;
    if (1000..=9998).contains(&value) {
        Ok(Some(year.to_string()))
    } else {
        Err("year is out of range")
    }
}

fn parse_day(raw: Option<&str>) -> std::result::Result<Option<String>, &'static str> {
    let Some(day) = non_empty(raw) else {
        return Ok(None);
    };
    if day.len() != 8 || !day.chars().all(|ch| ch.is_ascii_digit()) {
        return Err("day must be YYYYMMDD");
    }
    let year: i32 = day[0..4].parse().map_err(|_| "day must be YYYYMMDD")?;
    let month: u8 = day[4..6].parse().map_err(|_| "day must be YYYYMMDD")?;
    let day_of_month: u8 = day[6..8].parse().map_err(|_| "day must be YYYYMMDD")?;
    time::Date::from_calendar_date(
        year,
        time::Month::try_from(month).map_err(|_| "day must be YYYYMMDD")?,
        day_of_month,
    )
    .map_err(|_| "day is not a valid calendar date")?;
    Ok(Some(day.to_string()))
}

fn format_day_label(day: &str) -> String {
    if day.len() == 8 {
        format!("{}-{}-{}", &day[0..4], &day[4..6], &day[6..8])
    } else {
        day.to_string()
    }
}

fn format_date_ts(timestamp: &str) -> String {
    if timestamp.len() >= 8 {
        format!(
            "{}-{}-{}",
            &timestamp[0..4],
            &timestamp[4..6],
            &timestamp[6..8]
        )
    } else {
        timestamp.to_string()
    }
}

fn display_host(host_key: &str) -> String {
    let key = host_key.strip_suffix(')').unwrap_or(host_key);
    let (labels_part, port) = match key.rsplit_once(':') {
        Some((left, port)) if !port.is_empty() && port.chars().all(|ch| ch.is_ascii_digit()) => {
            (left, Some(port))
        }
        _ => (key, None),
    };
    let labels: Vec<&str> = labels_part
        .split(',')
        .filter(|label| !label.is_empty())
        .rev()
        .collect();
    let mut host = labels.join(".");
    if let Some(port) = port {
        host.push(':');
        host.push_str(port);
    }
    host
}

fn url_status_chips(
    encoded_url: &str,
    active: Option<ia_repo::StatusBand>,
    year: Option<&str>,
    day: Option<&str>,
) -> Vec<StatusChip> {
    let mut base = format!("/web?url={encoded_url}");
    if let Some(year) = year {
        base.push_str("&year=");
        base.push_str(year);
    }
    if let Some(day) = day {
        base.push_str("&day=");
        base.push_str(day);
    }
    let mut chips = vec![StatusChip {
        label: "All".to_string(),
        href: base.clone(),
        active: active.is_none(),
    }];
    for band in [
        ia_repo::StatusBand::Success,
        ia_repo::StatusBand::Redirect,
        ia_repo::StatusBand::Error,
    ] {
        let key = band.as_str();
        let label = match band {
            ia_repo::StatusBand::Error => "4xx-5xx",
            _ => key,
        };
        chips.push(StatusChip {
            label: label.to_string(),
            href: format!("{base}&status={key}"),
            active: active == Some(band),
        });
    }
    chips
}

fn site_href(query: &str, status: Option<ia_repo::StatusBand>, page: u32) -> String {
    let mut href = format!("/web/site?site={}", urlencode(query));
    if let Some(status) = status {
        href.push_str("&status=");
        href.push_str(status.as_str());
    }
    if page > 1 {
        href.push_str(&format!("&page={page}"));
    }
    href
}

fn site_status_chips(query: &str, active: Option<ia_repo::StatusBand>) -> Vec<StatusChip> {
    let mut chips = vec![StatusChip {
        label: "All".to_string(),
        href: site_href(query, None, 1),
        active: active.is_none(),
    }];
    for band in [
        ia_repo::StatusBand::Success,
        ia_repo::StatusBand::Redirect,
        ia_repo::StatusBand::Error,
    ] {
        let key = band.as_str();
        let label = match band {
            ia_repo::StatusBand::Error => "4xx-5xx",
            _ => key,
        };
        chips.push(StatusChip {
            label: label.to_string(),
            href: site_href(query, Some(band), 1),
            active: active == Some(band),
        });
    }
    chips
}

fn page_count(total: i64, page_size: i64) -> u32 {
    let size = page_size.max(1);
    if total <= 0 {
        1
    } else {
        u32::try_from((total + size - 1) / size)
            .unwrap_or(u32::MAX)
            .max(1)
    }
}

fn build_calendar(
    year: String,
    encoded_url: &str,
    status: Option<ia_repo::StatusBand>,
    day_counts: &HashMap<String, i64>,
    month_counts: &HashMap<String, i64>,
    selected_day: Option<&str>,
) -> Option<CalendarView> {
    let year_value: i32 = year.parse().ok()?;
    let status_suffix = match status {
        Some(band) => format!("&status={}", band.as_str()),
        None => String::new(),
    };
    let max = day_counts.values().copied().max().unwrap_or(0);
    let mut months = Vec::with_capacity(12);
    for month_number in 1..=12u8 {
        let month = time::Month::try_from(month_number).ok()?;
        let month_name = month.to_string();
        let first = time::Date::from_calendar_date(year_value, month, 1).ok()?;
        let (next_year, next_month) = if month_number == 12 {
            (year_value + 1, time::Month::January)
        } else {
            (year_value, time::Month::try_from(month_number + 1).ok()?)
        };
        let next_first = time::Date::from_calendar_date(next_year, next_month, 1).ok()?;
        let days = (next_first - time::Duration::days(1)).day();
        let offset = match first.weekday() {
            time::Weekday::Monday => 0u8,
            time::Weekday::Tuesday => 1,
            time::Weekday::Wednesday => 2,
            time::Weekday::Thursday => 3,
            time::Weekday::Friday => 4,
            time::Weekday::Saturday => 5,
            time::Weekday::Sunday => 6,
        };
        let mut cells = Vec::new();
        for _ in 0..offset {
            cells.push(CalCell {
                blank: true,
                ..CalCell::default()
            });
        }
        for day_of_month in 1..=days {
            let key = format!("{year_value:04}{month_number:02}{day_of_month:02}");
            let count = day_counts.get(&key).copied().unwrap_or(0);
            let intensity = if count == 0 {
                0
            } else if max <= 1 {
                2
            } else {
                (((count as f64 / max as f64) * 4.0).ceil() as u8).clamp(1, 4)
            };
            let href =
                format!("/web?url={encoded_url}&year={year_value:04}&day={key}{status_suffix}");
            let count_text = crate::view::format_count(count);
            let aria_label = format!(
                "{month_name} {day_of_month}, {year_value:04}: {count_text} capture{}",
                if count == 1 { "" } else { "s" }
            );
            cells.push(CalCell {
                blank: false,
                day: day_of_month.to_string(),
                count,
                count_label: if count > 0 { count_text } else { String::new() },
                aria_label,
                href,
                intensity,
                selected: selected_day == Some(key.as_str()),
            });
        }
        let month_key = format!("{month_number:02}");
        let month_total = month_counts.get(&month_key).copied().unwrap_or(0);
        months.push(CalMonth {
            name: month_name,
            total_label: if month_total > 0 {
                format!("{} captures", crate::view::format_count(month_total))
            } else {
                String::new()
            },
            cells,
        });
    }
    let total = day_counts.values().sum();
    let prev_year = year_value - 1;
    let next_year = year_value + 1;
    Some(CalendarView {
        year,
        total,
        months,
        prev_href: if year_value > 1000 {
            Some(format!(
                "/web?url={encoded_url}&year={prev_year:04}{status_suffix}"
            ))
        } else {
            None
        },
        prev_label: prev_year.to_string(),
        next_href: if year_value < 9999 {
            Some(format!(
                "/web?url={encoded_url}&year={next_year:04}{status_suffix}"
            ))
        } else {
            None
        },
        next_label: next_year.to_string(),
    })
}

fn parse_like_url(raw: &str) -> Option<Url> {
    let trimmed = raw.trim();
    if let Ok(url) = Url::parse(trimmed)
        && matches!(url.scheme(), "http" | "https")
    {
        return Some(url);
    }
    Url::parse(&format!("http://{trimmed}")).ok()
}

#[derive(Debug, Clone, Default)]
struct SiteSearch {
    query: String,
    title: String,
    host: String,
    ranges: Vec<(String, String)>,
    breadcrumbs: Vec<SiteCrumb>,
}

fn parse_site_search(raw: &str) -> std::result::Result<SiteSearch, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter a site or prefix such as example.com/* or *.example.com.".to_string());
    }
    if let Some(rest) = trimmed.strip_prefix("*.") {
        let host_raw = rest.trim_end_matches('/').trim();
        let host_name = match Host::parse(host_raw) {
            Ok(Host::Domain(domain)) => domain,
            _ => return Err(format!("{raw:?} is not a valid domain.")),
        };
        let host_key = ia_canonical::host_key(&host_name)
            .ok_or_else(|| format!("{raw:?} is not a valid domain."))?;
        let base = host_key
            .strip_suffix(')')
            .unwrap_or(host_key.as_str())
            .to_string();
        let host = display_host(&host_key);
        let query = format!("*.{host}");
        // Host keys include any port, so this range covers the default-port
        // domain and its subdomains; `example.com:8443` stays a separate host.
        let ranges = vec![
            ia_canonical::prefix_range(&host_key),
            ia_canonical::prefix_range(&format!("{base},")),
        ];
        let breadcrumbs = vec![SiteCrumb {
            label: query.clone(),
            href: site_href(&query, None, 1),
            current: true,
        }];
        return Ok(SiteSearch {
            query,
            title: format!("*.{host}"),
            host,
            ranges,
            breadcrumbs,
        });
    }
    let (typed_query, prefix_part) = match trimmed.strip_suffix('*') {
        Some(prefix) => (trimmed.to_string(), prefix.trim().to_string()),
        None => (format!("{trimmed}*"), trimmed.to_string()),
    };
    if prefix_part.contains('*') {
        return Err("Use a single trailing * for prefix searches.".to_string());
    }
    if prefix_part.is_empty() {
        return Err("Enter a site or prefix such as example.com/*.".to_string());
    }
    let key = ia_canonical::url_key(&prefix_part)
        .ok_or_else(|| format!("{raw:?} is not a valid site or URL prefix."))?;
    let parsed = parse_like_url(&prefix_part)
        .filter(|url| url.host_str().is_some())
        .ok_or_else(|| format!("{raw:?} is not a valid site or URL prefix."))?;
    let host_base = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let host = match parsed.port() {
        Some(port) => format!("{host_base}:{port}"),
        None => host_base,
    };
    let mut path = parsed.path().to_string();
    if path.is_empty() {
        path.push('/');
    }
    let query = typed_query;
    let title = query.clone();
    let ranges = vec![ia_canonical::prefix_range(&key)];
    let path_trimmed = path.trim_end_matches('/');
    let host_query = format!("{host}/*");
    let mut breadcrumbs = vec![SiteCrumb {
        label: host.clone(),
        href: site_href(
            if path_trimmed.is_empty() {
                &query
            } else {
                &host_query
            },
            None,
            1,
        ),
        current: path_trimmed.is_empty(),
    }];
    let mut accumulated = String::new();
    for segment in path.split('/').filter(|segment| !segment.is_empty()) {
        accumulated.push('/');
        accumulated.push_str(segment);
        let is_last = accumulated == path_trimmed;
        let crumb_query = if is_last {
            query.clone()
        } else {
            format!("{host}{accumulated}/*")
        };
        breadcrumbs.push(SiteCrumb {
            label: segment.to_string(),
            href: site_href(&crumb_query, None, 1),
            current: is_last,
        });
    }
    Ok(SiteSearch {
        query,
        title,
        host,
        ranges,
        breadcrumbs,
    })
}

fn record_error(slot: &mut Option<String>, err: impl ToString) {
    if slot.is_none() {
        *slot = Some(err.to_string());
    }
}

async fn load_landing_view(app: Option<&Arc<AppState>>, page: u32) -> WebView {
    let mut view = WebView::default();
    let Some(app) = app else {
        view.error = Some("No capture database is attached to this UI shard.".to_string());
        return view;
    };
    match landing_snapshot(app).await {
        Ok(snapshot) => {
            view.count = snapshot.total_captures;
            view.payload_count = snapshot.payload_captures;
            view.site_total = i64::try_from(snapshot.sites.len()).unwrap_or(i64::MAX);
            view.site_total_label = crate::view::format_count(view.site_total);
            view.site_pages = page_count(view.site_total, SITE_PAGE_SIZE);
            view.site_page = page.clamp(1, view.site_pages.max(1));
            let start =
                usize::try_from(i64::from(view.site_page.saturating_sub(1)) * SITE_PAGE_SIZE)
                    .unwrap_or(usize::MAX);
            let take = usize::try_from(SITE_PAGE_SIZE).unwrap_or(usize::MAX);
            view.sites = snapshot
                .sites
                .iter()
                .skip(start)
                .take(take)
                .map(|row| {
                    let host = display_host(&row.host_key);
                    let href = site_href(&format!("{host}/*"), None, 1);
                    SiteRowView {
                        host,
                        href,
                        captures: crate::view::format_count(row.captures),
                        urls: crate::view::format_count(row.urls),
                        first: format_date_ts(&row.first_ts),
                        last: format_date_ts(&row.last_ts),
                    }
                })
                .collect();
        }
        Err(err) => record_error(&mut view.error, err),
    }
    if view.site_page > 1 {
        view.sites_prev_href = Some(format!("/web?page={}", view.site_page - 1));
    }
    if view.site_page < view.site_pages {
        view.sites_next_href = Some(format!("/web?page={}", view.site_page + 1));
    }
    match ia_repo::list_recent_pages(&app.pool, RECENT_LIMIT).await {
        Ok(rows) => view.recent = rows.iter().map(capture_view).collect(),
        Err(err) => record_error(&mut view.error, err),
    }
    view
}

async fn load_url_view(
    app: Option<&Arc<AppState>>,
    url: &str,
    status: Option<ia_repo::StatusBand>,
    year: Option<&str>,
    day: Option<&str>,
) -> WebView {
    let target = normalize_web_url(url);
    let encoded = urlencode(&target);
    let mut view = WebView {
        target: target.clone(),
        timemap_href: format!("/web/timemap/{}", ia_replay::encode_original_url(&target)),
        timegate_href: format!("/web/timegate/{}", ia_replay::encode_original_url(&target)),
        status_chips: url_status_chips(&encoded, status, year, day),
        ..WebView::default()
    };
    let Some(app) = app else {
        view.error = Some("No capture database is attached to this UI shard.".to_string());
        return view;
    };
    if view.target.is_empty() {
        return load_landing_view(Some(app), 1).await;
    }
    let keys = url_key_variants(&view.target);
    if keys.is_empty() {
        view.error = Some(format!("{:?} is not an http(s) URL", view.target));
        return view;
    }
    match ia_repo::list_for_keys_band(&app.pool, &keys, status, 500).await {
        Ok(rows) => view.captures = rows.iter().map(capture_view).collect(),
        Err(err) => record_error(&mut view.error, err),
    }
    match ia_repo::count_for_keys_band(&app.pool, &keys, status).await {
        Ok(count) => view.count = count,
        Err(err) => record_error(&mut view.error, err),
    }
    match ia_repo::count_for_keys(&app.pool, &keys).await {
        Ok(count) => view.total_count = count,
        Err(err) => record_error(&mut view.error, err),
    }
    match ia_repo::count_with_payload_for_keys(&app.pool, &keys).await {
        Ok(count) => view.payload_count = count,
        Err(err) => record_error(&mut view.error, err),
    }
    view.without_payload_count = (view.total_count - view.payload_count).max(0);
    let mut bounds: Option<(String, String)> = None;
    match ia_repo::timestamp_bounds_for_keys(&app.pool, &keys).await {
        Ok(found) => bounds = found,
        Err(err) => record_error(&mut view.error, err),
    }
    match ia_repo::latest_with_payload_for_keys(&app.pool, &keys).await {
        Ok(Some(row)) => {
            view.latest_href = Some(ia_replay::replay_path(&row.timestamp_14, &row.original_url));
        }
        Ok(None) => {}
        Err(err) => record_error(&mut view.error, err),
    }
    let (first_ts, last_ts) = match &bounds {
        Some((first, last)) => (Some(first.as_str()), Some(last.as_str())),
        None => (None, None),
    };
    view.summary = capture_span_summary(
        view.total_count,
        view.without_payload_count,
        first_ts,
        last_ts,
    );
    let year_counts = match ia_repo::counts_by_year_band(&app.pool, &keys, status).await {
        Ok(rows) => rows,
        Err(err) => {
            record_error(&mut view.error, err);
            Vec::new()
        }
    };
    let max_count = year_counts
        .iter()
        .map(|(_, count)| *count)
        .max()
        .unwrap_or(0);
    let selected_year = year;
    let status_suffix = match status {
        Some(band) => format!("&status={}", band.as_str()),
        None => String::new(),
    };
    view.years = year_counts
        .into_iter()
        .map(|(year, count)| {
            let height = if max_count <= 0 {
                1
            } else {
                ((count.saturating_mul(20) + max_count - 1) / max_count).clamp(1, 20)
            };
            let selected = selected_year == Some(year.as_str());
            let label = crate::view::format_count(count);
            YearView {
                href: format!("/web?url={encoded}&year={year}{status_suffix}"),
                aria_label: format!(
                    "{year}: {label} capture{}",
                    if count == 1 { "" } else { "s" }
                ),
                year,
                height_class: format!("h{height}"),
                selected,
            }
        })
        .collect();
    if let Some(year) = year {
        let day_rows = match ia_repo::counts_by_day(&app.pool, &keys, year, status).await {
            Ok(rows) => rows,
            Err(err) => {
                record_error(&mut view.error, err);
                Vec::new()
            }
        };
        let month_rows = match ia_repo::counts_by_month(&app.pool, &keys, year, status).await {
            Ok(rows) => rows,
            Err(err) => {
                record_error(&mut view.error, err);
                Vec::new()
            }
        };
        let day_counts: HashMap<String, i64> = day_rows.into_iter().collect();
        let month_counts: HashMap<String, i64> = month_rows.into_iter().collect();
        view.calendar = build_calendar(
            year.to_string(),
            &encoded,
            status,
            &day_counts,
            &month_counts,
            day,
        );
    }
    if let Some(day) = day {
        match ia_repo::list_for_day(&app.pool, &keys, day, status, 500).await {
            Ok(rows) => {
                view.day = Some(DayView {
                    day: day.to_string(),
                    label: format_day_label(day),
                    captures: rows.iter().map(capture_view).collect(),
                });
            }
            Err(err) => view.error = Some(err.to_string()),
        }
    }
    view
}

async fn load_web_view(app: Option<&Arc<AppState>>, url: &str) -> WebView {
    let target = normalize_web_url(url);
    if target.is_empty() {
        load_landing_view(app, 1).await
    } else {
        load_url_view(app, &target, None, None, None).await
    }
}

async fn load_site_view(
    app: Option<&Arc<AppState>>,
    raw: &str,
    status: Option<ia_repo::StatusBand>,
    page: u32,
) -> std::result::Result<SiteView, String> {
    let mut view = SiteView {
        query: raw.trim().to_string(),
        status_chips: site_status_chips(raw.trim(), status),
        ..SiteView::default()
    };
    if raw.trim().is_empty() {
        view.error =
            Some("Enter a site or prefix such as example.com/* or *.example.com.".to_string());
        return Ok(view);
    }
    let search = parse_site_search(raw)?;
    view.query = search.query.clone();
    view.title = search.title.clone();
    view.host = search.host.clone();
    view.breadcrumbs = search.breadcrumbs.clone();
    view.status_chips = site_status_chips(&search.query, status);
    let Some(app) = app else {
        view.error = Some("No capture database is attached to this UI shard.".to_string());
        return Ok(view);
    };
    match ia_repo::count_site_urls(&app.pool, &search.ranges, status).await {
        Ok(total) => view.total = total,
        Err(err) => {
            record_error(&mut view.error, err);
            return Ok(view);
        }
    }
    view.total_label = crate::view::format_count(view.total);
    view.pages = page_count(view.total, SITE_PAGE_SIZE);
    view.page = page.clamp(1, view.pages.max(1));
    if view.page > 1 {
        view.prev_href = Some(site_href(&search.query, status, view.page - 1));
    }
    if view.page < view.pages {
        view.next_href = Some(site_href(&search.query, status, view.page + 1));
    }
    let offset = i64::from(view.page.saturating_sub(1)) * SITE_PAGE_SIZE;
    match ia_repo::list_site_urls(&app.pool, &search.ranges, status, SITE_PAGE_SIZE, offset).await {
        Ok(rows) => {
            view.urls = rows
                .into_iter()
                .map(|row| SiteUrlView {
                    href: format!("/web?url={}", urlencode(&row.original_url)),
                    original_url: row.original_url,
                    captures: crate::view::format_count(row.captures),
                    first: format_date_ts(&row.first_ts),
                    last: format_date_ts(&row.last_ts),
                    last_status: row
                        .last_status
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "—".to_string()),
                    status_css: status_css(row.last_status),
                })
                .collect();
        }
        Err(err) => record_error(&mut view.error, err),
    }
    Ok(view)
}

/// What the capture panel can offer (always shown on a URL page).
#[derive(Debug, Clone, Default)]
struct WebActions {
    target: String,
    crawl_enabled: bool,
    queue_available: bool,
}

#[derive(Debug, Clone)]
struct WebFlash {
    class: &'static str,
    message: String,
}

#[derive(Template)]
#[template(path = "reader/wayback.html")]
struct WaybackTmpl {
    theme: &'static str,
    nav: &'static str,
    view: WebView,
    actions: Option<WebActions>,
    flash: Option<WebFlash>,
    save: SavePanel,
    progress: Option<WebProgress>,
}

/// The "Save a page" form on the front page of the web archive.
struct SavePanel {
    /// False for visitors who may only read.
    allowed: bool,
    admin: bool,
    enabled: bool,
    why: &'static str,
}

impl SavePanel {
    fn new(app: Option<&Arc<AppState>>, principal: Option<&AuthPrincipal>) -> Self {
        let why = match app {
            Some(app) if !app.config.crawl.enabled => {
                "Saving from the live web is turned off. In config.toml set [crawl] enabled = true, or start Docker with LW_CRAWL_ENABLED=true, then restart LocalWayback."
            }
            Some(app) if app.jobs.is_some() => "",
            _ => {
                "Background jobs are not running, so nothing can be saved. Start the server with `localwayback serve`."
            }
        };
        Self {
            // With sign-in turned off there is no principal and everyone may write.
            allowed: principal.is_none_or(crate::routes::can_write),
            admin: principal.is_none_or(AuthPrincipal::is_admin),
            enabled: why.is_empty(),
            why,
        }
    }
}

/// How the last capture of the page being looked at went.
struct WebProgress {
    id: String,
    active: bool,
    status_class: &'static str,
    headline: &'static str,
    progress: String,
    percent: i64,
    note: String,
}

/// Shown while a save runs, and afterwards for a while or when it went wrong.
async fn web_progress(app: &AppState, target: &str) -> Option<WebProgress> {
    const RECENT_MS: i64 = 10 * 60_000;
    let run = match CrawlService::latest_run_for_url(&app.pool, target).await {
        Ok(run) => run?,
        Err(err) => {
            tracing::warn!(error = %err, "could not read crawl progress");
            return None;
        }
    };
    let view = crate::admin::crawl_run_view(&app.pool, &run, None).await;
    let recent = run
        .finished_at
        .is_some_and(|at| localwayback_core::ids::now_ms() - at < RECENT_MS);
    (view.active || recent || view.status_class == "bad").then_some(WebProgress {
        id: view.id,
        active: view.active,
        status_class: view.status_class,
        headline: view.headline,
        progress: view.progress,
        percent: view.percent,
        note: view.note,
    })
}

const BACKFILL_NOTE: &str = "Import queued. A background job asks the Internet Archive for up to 100 copies of this exact address. It can take a few minutes; reload this page to see them.";

fn web_flash(query: &WebQuery) -> Option<WebFlash> {
    if let Some(error) = query.error.as_deref().filter(|error| !error.is_empty()) {
        return Some(WebFlash {
            class: "s-bad-box",
            message: error.chars().take(400).collect(),
        });
    }

    let watch_label = match query.schedule.as_deref() {
        Some("hourly") => "every hour",
        Some("weekly") => "every week",
        _ => "every day",
    };
    let (class, message) = match (query.queued.as_deref()?, query.state.as_deref()) {
        ("backfill", _) => ("s-ok-box", BACKFILL_NOTE.to_string()),
        ("capture", Some("active")) | ("watch", Some("active")) => (
            "s-info-box",
            "This page is already being saved, so nothing was added."
                .to_string(),
        ),
        ("capture", Some("blocked")) | ("watch", Some("blocked")) => (
            "s-warn-box",
            "Saving this page is paused, so nothing was started. Resume it on the Crawler screen."
                .to_string(),
        ),
        ("capture", _) => (
            "s-ok-box",
            "Capture queued. It runs in the background, and the copy appears here when it is ready."
                .to_string(),
        ),
        ("watch", _) => (
            "s-ok-box",
            format!(
                "Watch queued. The first copy is being saved in the background. After that, this page and the pages it links to on the same site are saved {watch_label}. Pause or remove it on the Crawler screen."
            ),
        ),
        _ => return None,
    };
    Some(with_git_note(class, message, query))
}

/// Append one sentence about the automatic git mirror. A mirror that was not
/// queued turns a success box into a warning.
fn with_git_note(class: &'static str, message: String, query: &WebQuery) -> WebFlash {
    let detail: String = query
        .detail
        .as_deref()
        .unwrap_or_default()
        .chars()
        .take(300)
        .collect();
    let (warn, note) = match query.git.as_deref() {
        Some("queued") => {
            let repo: String = query
                .repo
                .as_deref()
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect();
            (false, format!("A git mirror was also queued for {repo}."))
        }
        Some("exists") => (
            false,
            "A git mirror was already registered and was queued again.".to_string(),
        ),
        Some("unavailable") => (
            true,
            "This looks like a git repository, but the job queue is not running, so no mirror was queued."
                .to_string(),
        ),
        Some("unsynced") => (
            true,
            format!(
                "This looks like a git repository and it was registered, but the mirror sync could not be queued: {detail}"
            ),
        ),
        Some("error") => (
            true,
            format!("This looks like a git repository, but it could not be registered: {detail}"),
        ),
        _ => return WebFlash { class, message },
    };
    let class = if warn && class == "s-ok-box" {
        "s-warn-box"
    } else {
        class
    };
    WebFlash {
        class,
        message: format!("{message} {note}"),
    }
}

/// Query parameters for the automatic git mirror of an explicit web action.
/// Empty when `target` is not a repository URL. Called only after the web
/// action itself was accepted, and never fails it.
async fn web_git_params(app: &AppState, target: &str) -> String {
    if !looks_like_git_repo_url(target) {
        return String::new();
    }
    match register_git_repo(app, target, "default").await {
        Ok(done) => {
            let repo = urlencode(&done.full_name());
            match &done.queue {
                GitQueueState::Queued if done.created => format!("&git=queued&repo={repo}"),
                GitQueueState::Queued => format!("&git=exists&repo={repo}"),
                GitQueueState::Unavailable => format!("&git=unavailable&repo={repo}"),
                GitQueueState::Failed(reason) => {
                    format!("&git=unsynced&repo={repo}&detail={}", urlencode(reason))
                }
            }
        }
        Err(message) => format!("&git=error&detail={}", urlencode(&message)),
    }
}

fn is_site_query(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty() && (trimmed.starts_with("*.") || trimmed.ends_with('*'))
}

fn invalid_query_response(theme: &'static str) -> Response {
    error_page(
        theme,
        StatusCode::BAD_REQUEST,
        "Invalid wayback query",
        "Check the year, day, status, site or page parameter and try again.",
    )
}

async fn web(
    Extension(Theme(theme)): Extension<Theme>,
    app: Option<Extension<Arc<AppState>>>,
    principal: Option<Extension<AuthPrincipal>>,
    Query(query): Query<WebQuery>,
) -> Response {
    let app = app.map(|Extension(app)| app);
    let raw = query
        .q
        .as_deref()
        .or(query.url.as_deref())
        .unwrap_or("")
        .trim()
        .to_string();
    let status = match parse_status(query.status.as_deref()) {
        Ok(status) => status,
        Err(_) => return invalid_query_response(theme),
    };
    let year = match parse_year(query.year.as_deref()) {
        Ok(year) => year,
        Err(_) => return invalid_query_response(theme),
    };
    let day = match parse_day(query.day.as_deref()) {
        Ok(day) => day,
        Err(_) => return invalid_query_response(theme),
    };
    let page = match parse_page(query.page.as_deref()) {
        Ok(page) => page,
        Err(_) => return invalid_query_response(theme),
    };
    if is_site_query(&raw) {
        let view = match load_site_view(app.as_ref(), &raw, status, page).await {
            Ok(view) => view,
            Err(_) => return invalid_query_response(theme),
        };
        return render(WaybackSiteTmpl {
            theme,
            nav: "web",
            view,
        });
    }
    let view = if raw.is_empty() {
        load_landing_view(app.as_ref(), page).await
    } else {
        load_url_view(app.as_ref(), &raw, status, year.as_deref(), day.as_deref()).await
    };
    let actions = match &app {
        Some(app) if !view.target.is_empty() && view.error.is_none() => Some(WebActions {
            target: view.target.clone(),
            crawl_enabled: app.config.crawl.enabled,
            queue_available: app.jobs.is_some(),
        }),
        _ => None,
    };
    let flash = web_flash(&query);
    let progress = match &app {
        Some(app) if !view.target.is_empty() => web_progress(app, &view.target).await,
        _ => None,
    };
    render(WaybackTmpl {
        theme,
        nav: "web",
        save: SavePanel::new(app.as_ref(), principal.as_deref()),
        view,
        actions,
        flash,
        progress,
    })
}

async fn web_site(
    Extension(Theme(theme)): Extension<Theme>,
    app: Option<Extension<Arc<AppState>>>,
    Query(query): Query<WebQuery>,
) -> Response {
    let app = app.map(|Extension(app)| app);
    let raw = query
        .site
        .as_deref()
        .or(query.q.as_deref())
        .or(query.url.as_deref())
        .unwrap_or("")
        .trim()
        .to_string();
    let status = match parse_status(query.status.as_deref()) {
        Ok(status) => status,
        Err(_) => return invalid_query_response(theme),
    };
    if parse_year(query.year.as_deref()).is_err() {
        return invalid_query_response(theme);
    }
    if parse_day(query.day.as_deref()).is_err() {
        return invalid_query_response(theme);
    }
    let page = match parse_page(query.page.as_deref()) {
        Ok(page) => page,
        Err(_) => return invalid_query_response(theme),
    };
    let view = match load_site_view(app.as_ref(), &raw, status, page).await {
        Ok(view) => view,
        Err(_) => return invalid_query_response(theme),
    };
    render(WaybackSiteTmpl {
        theme,
        nav: "web",
        view,
    })
}

#[derive(Debug, Deserialize, Default)]
struct WebActionForm {
    #[serde(default)]
    url: String,
    /// `page` or `linked` (capture only).
    #[serde(default)]
    reach: String,
    #[serde(default)]
    schedule: String,
}

fn web_redirect(url: &str, params: &str) -> Response {
    Redirect::to(&format!("/web?url={}&{params}", urlencode(url))).into_response()
}

fn web_error(url: &str, message: &str) -> Response {
    web_redirect(url, &format!("error={}", urlencode(message)))
}

/// Accept a scheme-less lookup such as `example.com/page` or `example.com:8080`
/// by assuming `https`. Without this, `Url::parse` reads `example.com` as a
/// scheme and the whole lookup is refused.
fn normalize_web_url(raw: &str) -> String {
    let url = raw.trim();
    // `Example.com` and `https://example.com/` are the same page to a person, so
    // they must reach the same captures and the same progress.
    if let Some(typed) = localwayback_crawl::canonical::typed_url(url) {
        return typed.to_string();
    }
    if url.is_empty() || url.contains("://") {
        url.to_string()
    } else if let Some(rest) = url.strip_prefix("//") {
        format!("https://{rest}")
    } else {
        format!("https://{url}")
    }
}

/// An http(s) URL with a host, trimmed. Anything else is refused up front.
fn web_action_target(raw: &str) -> Result<String, String> {
    let url = normalize_web_url(raw);
    let url = url.as_str();
    if url.is_empty() {
        return Err("A URL is required.".to_string());
    }
    if url.len() > 2048 {
        return Err("That URL is too long (limit 2048 characters).".to_string());
    }
    let parsed = Url::parse(url).map_err(|_| format!("{url:?} is not a valid URL."))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err("Only http and https URLs can be backfilled or captured.".to_string());
    }
    Ok(url.to_string())
}

/// Refuse loopback, private and link-local targets. A name that does not
/// resolve is allowed only when `allow_unresolvable` (a backfill asks archive.org,
/// which is the point for a dead site; a live capture needs DNS to work).
async fn web_action_public_target(url: &str, allow_unresolvable: bool) -> Result<(), String> {
    let check = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        localwayback_ia::ensure_public_url(url),
    )
    .await;
    match check {
        Ok(Ok(())) => Ok(()),
        Ok(Err(IaError::PrivateTarget(target))) => Err(format!(
            "Refusing a non-public target ({target}); only public hosts can be fetched."
        )),
        Ok(Err(_)) | Err(_) if allow_unresolvable => Ok(()),
        Ok(Err(err)) => Err(format!("Cannot use that URL: {err}.")),
        Err(_) => Err("Looking up that host timed out.".to_string()),
    }
}

async fn web_backfill(
    app: Option<Extension<Arc<AppState>>>,
    Form(form): Form<WebActionForm>,
) -> Response {
    let target = match web_action_target(&form.url) {
        Ok(target) => target,
        Err(message) => return web_error(&form.url, &message),
    };
    let Some(app) = app.map(|Extension(app)| app) else {
        return web_error(&target, "The job queue is not attached to this server.");
    };
    let Some(queue) = &app.jobs else {
        return web_error(
            &target,
            "The job queue is not running, so a backfill cannot be queued. Start the server with `localwayback serve`.",
        );
    };
    if let Err(message) = web_action_public_target(&target, true).await {
        return web_error(&target, &message);
    }
    let request = CdxRequest {
        url_pattern: target.clone(),
        match_type: Some("exact".to_string()),
        limit: Some(50),
        max_captures: Some(100),
        ..CdxRequest::default()
    };
    let payload = match serde_json::to_value(&request) {
        Ok(payload) => payload,
        Err(err) => return web_error(&target, &err.to_string()),
    };
    match queue
        .enqueue(localwayback_ia::IA_CDX_INGEST, &payload, 20)
        .await
    {
        Ok(_) => {
            let git = web_git_params(&app, &target).await;
            web_redirect(&target, &format!("queued=backfill{git}"))
        }
        Err(err) => web_error(&target, &format!("Could not queue the backfill: {err}")),
    }
}

async fn web_capture(
    app: Option<Extension<Arc<AppState>>>,
    Form(form): Form<WebActionForm>,
) -> Response {
    // The "Save a page" form has a Repeat list; "once" is empty.
    match (form.schedule.trim(), WatchSchedule::parse(&form.schedule)) {
        ("", _) => web_crawl_action(app, form, None).await,
        (_, Some(schedule)) => web_crawl_action(app, form, Some(schedule)).await,
        (_, None) => web_error(
            &form.url,
            "Choose hourly, daily or weekly for how often to save it again.",
        ),
    }
}

async fn web_watch(
    app: Option<Extension<Arc<AppState>>>,
    Form(form): Form<WebActionForm>,
) -> Response {
    let schedule = if form.schedule.trim().is_empty() {
        Some(WatchSchedule::Daily)
    } else {
        WatchSchedule::parse(&form.schedule)
    };
    let Some(schedule) = schedule else {
        return web_error(
            &form.url,
            "Choose hourly, daily or weekly for how often to re-crawl.",
        );
    };
    web_crawl_action(app, form, Some(schedule)).await
}

/// Capture now (`watch = None`) or capture and keep watching.
async fn web_crawl_action(
    app: Option<Extension<Arc<AppState>>>,
    form: WebActionForm,
    watch: Option<WatchSchedule>,
) -> Response {
    let target = match web_action_target(&form.url) {
        Ok(target) => target,
        Err(message) => return web_error(&form.url, &message),
    };
    let Some(app) = app.map(|Extension(app)| app) else {
        return web_error(&target, "The crawler is not attached to this server.");
    };
    if !app.config.crawl.enabled {
        return web_error(
            &target,
            "The crawler is disabled, so this page cannot be captured. Set `[crawl] enabled = true` in config.toml and restart; the Internet Archive backfill still works.",
        );
    }
    let Some(queue) = &app.jobs else {
        return web_error(
            &target,
            "The job queue is not running, so a crawl cannot be queued. Start the server with `localwayback serve`.",
        );
    };
    if !app.config.crawl.allow_private_targets
        && let Err(message) = web_action_public_target(&target, false).await
    {
        return web_error(&target, &message);
    }
    let service = match CrawlService::new(
        app.pool.clone(),
        app.config.clone(),
        None,
        app.data_dir.clone(),
        None,
        Some(queue.clone()),
    ) {
        Ok(service) => service,
        Err(err) => return web_error(&target, &err.to_string()),
    };
    let Some(reach) = CaptureReach::parse(&form.reach) else {
        return web_error(
            &target,
            "Choose this page, or this page and the ones under it.",
        );
    };
    match service.queue_url_capture(&target, watch, reach).await {
        Ok(outcome) => {
            let kind = if watch.is_some() { "watch" } else { "capture" };
            let state = match outcome.run {
                UrlSeedRunState::Started => "started",
                UrlSeedRunState::AlreadyActive => "active",
                UrlSeedRunState::Blocked => "blocked",
            };
            let schedule = watch.map(WatchSchedule::as_str).unwrap_or_default();
            let git = web_git_params(&app, &target).await;
            web_redirect(
                &target,
                &format!("queued={kind}&state={state}&schedule={schedule}{git}"),
            )
        }
        Err(CrawlError::Disabled) => web_error(&target, "The crawler is disabled."),
        Err(err) => web_error(&target, &format!("Could not start the crawl: {err}")),
    }
}

#[derive(Debug, Clone, Default)]
struct ReplayNav {
    timestamp: String,
    display: String,
    href: String,
}

#[derive(Debug, Clone, Default)]
struct ReplayCaptureView {
    url: String,
    display: String,
    requested_display: String,
    status: String,
    mime: String,
    origin: String,
    origin_css: String,
    by_line: String,
    payload: bool,
    live: bool,
    nearest: bool,
    frame_href: String,
    scripted: bool,
    raw_href: String,
    timegate_href: String,
    timemap_href: String,
    all_href: String,
    previous: Option<ReplayNav>,
    next: Option<ReplayNav>,
    note: Option<String>,
    error: Option<String>,
}

#[derive(Template)]
#[template(path = "reader/replay.html")]
struct ReplayTmpl {
    theme: &'static str,
    nav: &'static str,
    url: String,
    requested_timestamp: String,
    capture: Option<ReplayCaptureView>,
    error: Option<String>,
    years: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplayMode {
    /// Our chrome: banner plus sandboxed iframe.
    Frame,
    /// The rewritten document served into the iframe.
    Inner,
    /// Unmodified captured bytes for debugging (`id_`).
    Raw,
}

fn split_replay_segment(segment: &str) -> (String, ReplayMode) {
    for (suffix, mode) in [
        ("id_", ReplayMode::Raw),
        ("if_", ReplayMode::Inner),
        ("im_", ReplayMode::Inner),
        ("cs_", ReplayMode::Inner),
    ] {
        if let Some(base) = segment.strip_suffix(suffix) {
            return (base.to_string(), mode);
        }
    }
    (segment.to_string(), ReplayMode::Frame)
}

fn essence_of(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// Rewritten HTML/CSS is always UTF-8 regardless of the archived charset.
fn utf8_content_type(content_type: &str) -> String {
    format!("{}; charset=utf-8", essence_of(content_type))
}

impl ReplayMode {
    fn suffix(self) -> &'static str {
        match self {
            Self::Frame => "",
            Self::Inner => "if_",
            Self::Raw => "id_",
        }
    }
}

fn safe_header(value: &str) -> Option<HeaderValue> {
    if value.is_empty() || value.bytes().any(|byte| byte < 0x20 || byte == 0x7f) {
        return None;
    }
    HeaderValue::from_str(value).ok()
}

fn capture_headers(
    app: &AppState,
    capture: &ia_repo::CaptureRecord,
    relation: ia_replay::NearestRelation,
    requested_timestamp: &str,
) -> Vec<(HeaderName, HeaderValue)> {
    let mut out = Vec::new();
    if let Some(date) = ia_replay::http_date(&capture.timestamp_14)
        && let Some(value) = safe_header(&date)
    {
        out.push((HeaderName::from_static("memento-datetime"), value));
    }
    let base = app.config.server.base_url.trim_end_matches('/');
    if let Ok(original) = Url::parse(&capture.original_url) {
        let encoded = ia_replay::encode_original_url(original.as_str());
        let link = format!(
            "<{}>; rel=\"original\", <{base}/web/timegate/{encoded}>; rel=\"timegate\", \
             <{base}/web/timemap/{encoded}>; rel=\"timemap\"; \
             type=\"application/link-format\"",
            original.as_str()
        );
        if let Some(value) = safe_header(&link) {
            out.push((header::LINK, value));
        }
        if let Some(value) = safe_header(original.as_str()) {
            out.push((HeaderName::from_static("x-archive-orig-url"), value.clone()));
            out.push((HeaderName::from_static("x-lw-upstream-url"), value));
        }
    }
    if let Some(value) = safe_header(&capture.timestamp_14) {
        out.push((
            HeaderName::from_static("x-archive-capture-timestamp"),
            value.clone(),
        ));
        out.push((HeaderName::from_static("x-lw-captured-at"), value));
    }
    if let Some(value) = safe_header(&capture.origin) {
        out.push((HeaderName::from_static("x-archive-origin"), value.clone()));
        out.push((HeaderName::from_static("x-lw-origin"), value));
    }
    if let Some(value) = safe_header(&capture.source_type) {
        out.push((HeaderName::from_static("x-archive-source"), value));
    }
    if let Some(status) = capture.status
        && let Some(value) = safe_header(&status.to_string())
    {
        out.push((HeaderName::from_static("x-archive-status"), value));
    }
    if relation == ia_replay::NearestRelation::After {
        if let Some(value) = safe_header(&capture.timestamp_14) {
            out.push((HeaderName::from_static("x-archive-nearest"), value));
        }
        out.push((
            HeaderName::from_static("x-archive-nearest-relation"),
            HeaderValue::from_static("after"),
        ));
    }
    if relation != ia_replay::NearestRelation::Exact
        && let Some(value) = safe_header(requested_timestamp)
    {
        out.push((
            HeaderName::from_static("x-archive-requested-timestamp"),
            value,
        ));
    }
    out
}

fn with_capture_headers(
    mut builder: axum::http::response::Builder,
    app: &AppState,
    capture: &ia_repo::CaptureRecord,
    relation: ia_replay::NearestRelation,
    requested_timestamp: &str,
) -> axum::http::response::Builder {
    for (name, value) in capture_headers(app, capture, relation, requested_timestamp) {
        builder = builder.header(name, value);
    }
    builder
}

#[allow(clippy::too_many_arguments)]
fn payload_response(
    theme: &'static str,
    app: &AppState,
    capture: &ia_repo::CaptureRecord,
    payload: &ia_replay::ReplayPayload,
    relation: ia_replay::NearestRelation,
    requested_timestamp: &str,
    content_type: &str,
    mode: ReplayMode,
    rewrite_config: &ia_replay::RewriteConfig,
    csp: &str,
    body: Body,
) -> Response {
    let status = if payload.headers.is_empty() && payload.content_type.is_none() {
        capture
            .status
            .and_then(|status| u16::try_from(status).ok())
            .unwrap_or(payload.status)
    } else {
        payload.status
    };
    let mut builder =
        Response::builder().status(StatusCode::from_u16(status).unwrap_or(StatusCode::OK));
    let content_type = HeaderValue::from_str(content_type)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    builder = builder.header(header::CONTENT_TYPE, content_type);
    for (name, value) in ia_replay::sanitize_headers(&payload.headers) {
        if let (Ok(name), Some(value)) =
            (HeaderName::from_bytes(name.as_bytes()), safe_header(&value))
        {
            builder = builder.header(name, value);
        }
    }
    if (300..400).contains(&status)
        && let Some(location) = payload
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("location"))
            .map(|(_, value)| value.as_str())
        && let Ok(base) = Url::parse(&capture.original_url)
        && let Some(rewritten) = ia_replay::rewrite_redirect_location_with_config(
            location,
            &base,
            rewrite_config,
            mode.suffix(),
        )
        && let Some(value) = safe_header(&rewritten)
    {
        builder = builder.header(header::LOCATION, value);
    }
    builder = builder
        .header(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_str(csp)
                .unwrap_or_else(|_| HeaderValue::from_static("default-src 'none'")),
        )
        .header(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=300"),
        )
        .header("x-archive-replay", HeaderValue::from_static("1"));
    builder = with_capture_headers(builder, app, capture, relation, requested_timestamp);
    builder.body(body).unwrap_or_else(|_| {
        error_page(
            theme,
            StatusCode::INTERNAL_SERVER_ERROR,
            "Replay failed",
            "The capture headers could not be serialised.",
        )
    })
}

fn error_page(
    theme: &'static str,
    status: StatusCode,
    heading: &'static str,
    detail: &'static str,
) -> Response {
    let mut response = render(NotFoundTmpl {
        theme,
        nav: "web",
        heading,
        detail,
    });
    *response.status_mut() = status;
    response
}

fn replay_nav(row: Option<&ia_repo::CaptureRecord>, url: &str) -> Option<ReplayNav> {
    row.map(|row| ReplayNav {
        timestamp: row.timestamp_14.clone(),
        display: row.display_timestamp(),
        href: ia_replay::replay_path(&row.timestamp_14, url),
    })
}

fn display_timestamp_14(timestamp: &str) -> String {
    if timestamp.len() >= 14 {
        format!(
            "{}-{}-{} {}:{}:{}",
            &timestamp[0..4],
            &timestamp[4..6],
            &timestamp[6..8],
            &timestamp[8..10],
            &timestamp[10..12],
            &timestamp[12..14]
        )
    } else {
        timestamp.to_string()
    }
}

#[derive(Debug, Clone)]
struct ReplayOriginInfo {
    base: String,
    prefix: String,
}

impl ReplayOriginInfo {
    fn frame_href(&self, timestamp_14: &str, original_url: &str) -> String {
        format!(
            "{}{}{}if_/{}",
            self.base,
            self.prefix,
            timestamp_14,
            ia_replay::encode_original_url(original_url)
        )
    }
}

async fn replay_origin_info(
    app: &AppState,
    timestamp_14: &str,
    original_url: &str,
    request_host: Option<&str>,
) -> Option<ReplayOriginInfo> {
    if !app.config.wayback.replay_enabled() {
        return None;
    }
    let base = app.config.wayback.replay_base_url_trimmed()?.to_string();
    let ui_host = host_from_url(&app.config.server.base_url)?;
    let replay_host = host_from_url(&base)?;
    let host = request_host?;
    if host != ui_host || host == replay_host {
        return None;
    }
    let archived_origin = archived_origin_from_url(original_url)?;
    let token = if replay_auth_enabled(app) {
        let secret = match app.replay_secret().await {
            Ok(secret) => secret,
            Err(err) => {
                tracing::warn!(error = %err, "replay secret unavailable");
                return None;
            }
        };
        let now_secs = u64::try_from(localwayback_core::ids::now_ms().max(0)).unwrap_or(0) / 1000;
        Some(ia_replay::mint_replay_token(
            &secret,
            timestamp_14,
            &archived_origin,
            now_secs,
        ))
    } else {
        None
    };
    let prefix = match token {
        Some(token) => format!("/r/{token}/"),
        None => "/web/".to_string(),
    };
    Some(ReplayOriginInfo { base, prefix })
}

fn archived_origin_from_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let origin = url.origin().ascii_serialization();
    (origin != "null").then_some(origin)
}

fn frame_href_for(
    origin: Option<&ReplayOriginInfo>,
    timestamp_14: &str,
    original_url: &str,
) -> String {
    match origin {
        Some(info) => info.frame_href(timestamp_14, original_url),
        None => ia_replay::replay_frame_path(timestamp_14, original_url),
    }
}

async fn replay_rewrite_config(
    app: &AppState,
    page_url: &Url,
    timestamp_14: &str,
    prefix: &str,
    scripted: bool,
    token_present: bool,
) -> Result<ia_replay::RewriteConfig, String> {
    let origin = page_url.origin().ascii_serialization();
    let mut config = if token_present {
        let secret = app.replay_secret().await?;
        let now_secs = u64::try_from(localwayback_core::ids::now_ms().max(0)).unwrap_or(0) / 1000;
        let shim_prefix = format!(
            "/r/{}/",
            ia_replay::mint_replay_token(&secret, timestamp_14, &origin, now_secs)
        );
        ia_replay::RewriteConfig::with_token(timestamp_14, secret, now_secs, &shim_prefix)
    } else {
        ia_replay::RewriteConfig::with_prefix(timestamp_14, prefix)
    };
    if scripted {
        config = config.with_shim(&origin);
    }
    Ok(config)
}

#[allow(clippy::too_many_arguments)]
async fn replay_missing(
    app: &AppState,
    theme: &'static str,
    url: &str,
    requested_timestamp: &str,
    capture: Option<ia_repo::CaptureRecord>,
    error: String,
    request_host: Option<&str>,
) -> Response {
    let keys = url_key_variants(url);
    let years = if keys.is_empty() {
        Vec::new()
    } else {
        ia_repo::counts_by_year(&app.pool, &keys)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|(year, count)| format!("{year} ({count})"))
            .collect()
    };
    let origin_info = match &capture {
        Some(row) => {
            replay_origin_info(app, &row.timestamp_14, &row.original_url, request_host).await
        }
        None => None,
    };
    let capture = capture.map(|row| {
        let mut view = replay_view_for(
            &row,
            url,
            requested_timestamp,
            ia_replay::NearestRelation::Exact,
            origin_info.as_ref(),
        );
        view.payload = false;
        view.error = Some(error.clone());
        view
    });
    let mut response = render(ReplayTmpl {
        theme,
        nav: "web",
        url: url.to_string(),
        requested_timestamp: requested_timestamp.to_string(),
        capture,
        error: Some(error),
        years,
    });
    *response.status_mut() = StatusCode::NOT_FOUND;
    response
}

fn replay_view_for(
    row: &ia_repo::CaptureRecord,
    requested_url: &str,
    requested_timestamp: &str,
    relation: ia_replay::NearestRelation,
    origin_info: Option<&ReplayOriginInfo>,
) -> ReplayCaptureView {
    let original = if row.original_url.is_empty() {
        requested_url.to_string()
    } else {
        row.original_url.clone()
    };
    ReplayCaptureView {
        url: original.clone(),
        display: row.display_timestamp(),
        requested_display: display_timestamp_14(requested_timestamp),
        status: row
            .status
            .map(|status| status.to_string())
            .unwrap_or_else(|| "—".to_string()),
        mime: row.mime.clone().unwrap_or_else(|| "—".to_string()),
        origin: crate::view::capture_origin_label(&row.origin),
        origin_css: capture_origin_css(&row.origin),
        by_line: ia_replay::capture_by_line(&row.origin, &row.display_timestamp()),
        payload: *row.payload_present || row.warc_blob_hash.is_some(),
        live: false,
        nearest: relation == ia_replay::NearestRelation::After,
        frame_href: frame_href_for(origin_info, &row.timestamp_14, &original),
        scripted: origin_info.is_some(),
        raw_href: ia_replay::replay_raw_path(&row.timestamp_14, &original),
        timegate_href: format!(
            "/web/timegate/{}",
            ia_replay::encode_original_url(&original)
        ),
        timemap_href: format!("/web/timemap/{}", ia_replay::encode_original_url(&original)),
        all_href: format!(
            "/web?url={}",
            url::form_urlencoded::byte_serialize(original.as_bytes()).collect::<String>()
        ),
        previous: None,
        next: None,
        note: None,
        error: None,
    }
}

async fn fallback_ia_payload(
    app: &AppState,
    capture: &ia_repo::CaptureRecord,
    max_bytes: u64,
) -> localwayback_ia::Result<ia_replay::ReplayPayload> {
    let client = IaClient::with_defaults();
    let directory = app.data_dir.join("tmp").join("replay");
    tokio::fs::create_dir_all(&directory).await?;
    let destination = directory.join(format!("{}.bin", new_id()));
    client
        .fetch_capture(&capture.timestamp_14, &capture.original_url, &destination)
        .await?;
    let size = tokio::fs::metadata(&destination)
        .await
        .map(|meta| meta.len())
        .unwrap_or(0);
    let request = IngestRequest {
        filename: format!("replay-{}.bin", capture.timestamp_14),
        claimed_mime: capture.mime.clone(),
        title: Some(capture.original_url.clone()),
        collection_id: None,
        tags: vec!["source:ia-wayback".to_string()],
        origin: Origin::IaWayback.as_str().to_string(),
        source_type: "ia_wayback".to_string(),
        source_ref: Some(format!(
            "web.archive.org/web/{}/{}",
            capture.timestamp_14, capture.original_url
        )),
        source_path: None,
        placement_key: None,
        size_hint: Some(size),
        pinned: false,
        actor: "replay".to_string(),
        provenance_json: None,
    };
    let outcome = app.ingest.ingest_path(&destination, request).await?;
    let mime = capture
        .mime
        .clone()
        .unwrap_or_else(|| outcome.detected.mime.clone());
    ia_repo::set_payload(
        &app.pool,
        &capture.id,
        &outcome.blob_hash,
        outcome.size_bytes,
        Some(mime.as_str()),
    )
    .await?;
    let _ = tokio::fs::remove_file(&destination).await;
    let updated = ia_repo::get(&app.pool, &capture.id)
        .await?
        .ok_or_else(|| localwayback_ia::IaError::NoPayload(capture.id.clone()))?;
    let mut payload = ia_replay::load_payload(&app.router, &app.pool, &updated, max_bytes).await?;
    if payload.content_type.is_none() {
        payload.content_type = updated.mime.clone();
    }
    Ok(payload)
}

async fn web_replay(
    Extension(Theme(theme)): Extension<Theme>,
    app: Option<Extension<Arc<AppState>>>,
    origin: Option<Extension<ReplayOrigin>>,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    Path((segment, url)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(Extension(app)) = app else {
        return error_page(
            theme,
            StatusCode::SERVICE_UNAVAILABLE,
            "Replay unavailable",
            "No capture database is attached to this UI shard.",
        );
    };
    let request_host = request_host(&headers, uri.authority());
    web_replay_inner(
        app,
        theme,
        segment,
        url,
        headers,
        origin.is_some(),
        None,
        request_host,
    )
    .await
}

async fn web_replay_token(
    Extension(Theme(theme)): Extension<Theme>,
    app: Option<Extension<Arc<AppState>>>,
    origin: Option<Extension<ReplayOrigin>>,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    Path((token, segment, url)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    if origin.is_none() {
        return error_page(
            theme,
            StatusCode::NOT_FOUND,
            "Not found",
            "The replay token route is only served by the replay origin.",
        );
    }
    let Some(Extension(app)) = app else {
        return error_page(
            theme,
            StatusCode::SERVICE_UNAVAILABLE,
            "Replay unavailable",
            "No capture database is attached to this UI shard.",
        );
    };
    let (raw_timestamp, _) = split_replay_segment(&segment);
    let requested_timestamp = ia_replay::normalize_requested_timestamp(&raw_timestamp);
    let secret = match app.replay_secret().await {
        Ok(secret) => secret,
        Err(err) => {
            tracing::warn!(error = %err, "replay secret unavailable");
            return error_page(
                theme,
                StatusCode::INTERNAL_SERVER_ERROR,
                "Replay unavailable",
                "The replay token signing key could not be loaded.",
            );
        }
    };
    let archived_origin = archived_origin_from_url(&url).unwrap_or_default();
    let now_secs = u64::try_from(localwayback_core::ids::now_ms().max(0)).unwrap_or(0) / 1000;
    if !ia_replay::verify_replay_token(
        &secret,
        &token,
        &requested_timestamp,
        &archived_origin,
        now_secs,
    ) {
        return error_page(
            theme,
            StatusCode::FORBIDDEN,
            "Replay token invalid",
            "This replay link is invalid or expired. Reload the capture page.",
        );
    }
    let request_host = request_host(&headers, uri.authority());
    web_replay_inner(
        app,
        theme,
        segment,
        url,
        headers,
        true,
        Some(token),
        request_host,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn web_replay_inner(
    app: Arc<AppState>,
    theme: &'static str,
    segment: String,
    url: String,
    headers: HeaderMap,
    on_replay_origin: bool,
    token: Option<String>,
    request_host: Option<String>,
) -> Response {
    if on_replay_origin && replay_auth_enabled(&app) && token.is_none() {
        return error_page(
            theme,
            StatusCode::FORBIDDEN,
            "Replay token required",
            "This replay listener only accepts links minted by the capture page.",
        );
    }
    let (raw_timestamp, mut mode) = split_replay_segment(&segment);
    let iframe_dest = headers
        .get("sec-fetch-dest")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("iframe"));
    if mode == ReplayMode::Frame && (iframe_dest || on_replay_origin) {
        mode = ReplayMode::Inner;
    }
    let prefix = if on_replay_origin {
        match &token {
            Some(token) => format!("/r/{token}/"),
            None => "/web/".to_string(),
        }
    } else {
        "/web/".to_string()
    };
    // Scripted replay is derived solely from the replay-origin marker, never
    // from token or configuration alone.
    let scripted = on_replay_origin;
    let replay_csp = if scripted {
        replay_origin_csp(&app)
    } else {
        REPLAY_CSP.to_string()
    };
    let requested_timestamp = ia_replay::normalize_requested_timestamp(&raw_timestamp);
    let keys = url_key_variants(&url);
    if keys.is_empty() {
        return replay_missing(
            &app,
            theme,
            &url,
            &requested_timestamp,
            None,
            format!("{url:?} is not an http(s) URL, so it cannot be replayed."),
            request_host.as_deref(),
        )
        .await;
    }

    let capture = match ia_repo::nearest(&app.pool, &keys, &requested_timestamp).await {
        Ok(Some(capture)) => capture,
        Ok(None) => {
            return replay_missing(
                &app,
                theme,
                &url,
                &requested_timestamp,
                None,
                format!("No capture of {url} is indexed at or near {requested_timestamp}."),
                request_host.as_deref(),
            )
            .await;
        }
        Err(err) => {
            tracing::warn!(error = %err, "capture index lookup failed");
            return error_page(
                theme,
                StatusCode::INTERNAL_SERVER_ERROR,
                "Replay lookup failed",
                "The capture index could not be queried.",
            );
        }
    };
    let relation = ia_replay::nearest_relation(&capture.timestamp_14, &requested_timestamp);
    let max_payload = app.config.wayback.max_payload_bytes;
    // Token URLs are bound to the requested timestamp; every rewritten link
    // (including nested assets whose nearest capture differs) must keep it so
    // the token stays valid.
    let link_timestamp = if token.is_some() {
        requested_timestamp.clone()
    } else {
        capture.timestamp_14.clone()
    };

    if capture.status == Some(304) {
        return missing_asset_response(
            &app,
            theme,
            &url,
            &requested_timestamp,
            capture,
            mode,
            "This capture recorded HTTP 304 Not Modified, so the server sent no body to replay.",
            max_payload,
            &prefix,
            scripted,
            &replay_csp,
            &link_timestamp,
            token.is_some(),
            request_host.as_deref(),
        )
        .await;
    }

    if !*capture.payload_present && capture.warc_blob_hash.is_none() {
        return missing_asset_response(
            &app,
            theme,
            &url,
            &requested_timestamp,
            capture,
            mode,
            "This capture is indexed, but its bytes were never stored.",
            max_payload,
            &prefix,
            scripted,
            &replay_csp,
            &link_timestamp,
            token.is_some(),
            request_host.as_deref(),
        )
        .await;
    }

    let mut payload =
        match ia_replay::load_payload(&app.router, &app.pool, &capture, max_payload).await {
            Ok(payload) => payload,
            Err(localwayback_ia::IaError::NoPayload(_)) => {
                return missing_asset_response(
                    &app,
                    theme,
                    &url,
                    &requested_timestamp,
                    capture,
                    mode,
                    "The capture row points at a payload that is no longer in the blob store.",
                    max_payload,
                    &prefix,
                    scripted,
                    &replay_csp,
                    &link_timestamp,
                    token.is_some(),
                    request_host.as_deref(),
                )
                .await;
            }
            Err(localwayback_ia::IaError::PayloadTooLarge(_)) => {
                return error_page(
                    theme,
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "Capture too large to replay",
                    "This payload exceeds wayback.max_payload_bytes.",
                );
            }
            Err(err) => {
                tracing::warn!(error = %err, "stored replay payload could not be read");
                return error_page(
                    theme,
                    StatusCode::BAD_GATEWAY,
                    "Replay failed",
                    "The stored payload could not be read from the blob store.",
                );
            }
        };

    let content_type = payload
        .content_type
        .clone()
        .or_else(|| capture.mime.clone())
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let essence = essence_of(&content_type);
    let is_html = essence == "text/html" || essence == "application/xhtml+xml";
    let is_css = essence == "text/css";
    let original = if capture.original_url.trim().is_empty() {
        url.clone()
    } else {
        capture.original_url.clone()
    };
    let page_url = Url::parse(&original)
        .or_else(|_| Url::parse(&url))
        .unwrap_or_else(|_| Url::parse("http://invalid.local/").expect("static URL"));
    let link_config = match replay_rewrite_config(
        &app,
        &page_url,
        &link_timestamp,
        &prefix,
        scripted,
        token.is_some(),
    )
    .await
    {
        Ok(config) => config,
        Err(err) => {
            tracing::warn!(error = %err, "replay token key unavailable");
            return error_page(
                theme,
                StatusCode::INTERNAL_SERVER_ERROR,
                "Replay unavailable",
                "The replay token signing key could not be loaded.",
            );
        }
    };

    let effective_status = if payload.headers.is_empty() && payload.content_type.is_none() {
        capture
            .status
            .and_then(|status| u16::try_from(status).ok())
            .unwrap_or(payload.status)
    } else {
        payload.status
    };
    let redirect_with_location = (300..400).contains(&effective_status)
        && payload
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("location"));

    if mode == ReplayMode::Frame && is_html && !redirect_with_location {
        return render_replay_frame(
            &app,
            theme,
            &url,
            &requested_timestamp,
            capture,
            relation,
            &content_type,
            payload.body.len() as u64,
            request_host.as_deref(),
        )
        .await;
    }

    if mode == ReplayMode::Raw {
        let body = std::mem::take(&mut payload.body);
        return payload_response(
            theme,
            &app,
            &capture,
            &payload,
            relation,
            &requested_timestamp,
            &content_type,
            mode,
            &link_config,
            "sandbox",
            Body::from(body),
        );
    }

    if is_html {
        let max_rewrite = app.config.wayback.max_rewrite_bytes as usize;
        let raw_body = std::mem::take(&mut payload.body);
        let decoded = ia_replay::decode_html(&raw_body, Some(&content_type));
        let body = if decoded.len() > max_rewrite {
            let stream = ia_replay::rewrite_html_stream_with_config(
                decoded.into_bytes(),
                page_url.clone(),
                link_config.clone(),
                64 * 1024,
            );
            Body::from_stream(stream)
        } else {
            let rewritten = ia_replay::rewrite_html_with_config(&decoded, &page_url, &link_config);
            Body::from(rewritten)
        };
        let content_type = utf8_content_type(&content_type);
        return payload_response(
            theme,
            &app,
            &capture,
            &payload,
            relation,
            &requested_timestamp,
            &content_type,
            mode,
            &link_config,
            &replay_csp,
            body,
        );
    }

    if is_css {
        let text = ia_replay::decode_css(&payload.body, Some(&content_type));
        let rewritten = ia_replay::rewrite_css_with_config(&text, &page_url, &link_config);
        let content_type = utf8_content_type(&content_type);
        let css_csp = if scripted {
            replay_csp.as_str()
        } else {
            "default-src 'none'"
        };
        return payload_response(
            theme,
            &app,
            &capture,
            &payload,
            relation,
            &requested_timestamp,
            &content_type,
            mode,
            &link_config,
            css_csp,
            Body::from(rewritten),
        );
    }

    let body = std::mem::take(&mut payload.body);
    payload_response(
        theme,
        &app,
        &capture,
        &payload,
        relation,
        &requested_timestamp,
        &content_type,
        mode,
        &link_config,
        "default-src 'none'",
        Body::from(body),
    )
}

#[allow(clippy::too_many_arguments)]
async fn missing_asset_response(
    app: &AppState,
    theme: &'static str,
    url: &str,
    requested_timestamp: &str,
    capture: ia_repo::CaptureRecord,
    mode: ReplayMode,
    reason: &str,
    max_payload: u64,
    prefix: &str,
    scripted: bool,
    replay_csp: &str,
    rewrite_timestamp: &str,
    token_present: bool,
    request_host: Option<&str>,
) -> Response {
    use localwayback_core::config::MissingAssetPolicy;
    match app.config.wayback.missing_asset {
        MissingAssetPolicy::Offline => {
            let message = format!(
                "{reason} Missing-asset policy is \u{201c}offline\u{201d}, so no live request was made. \
                 The capture is known; only its payload is absent."
            );
            replay_missing(
                app,
                theme,
                url,
                requested_timestamp,
                Some(capture),
                message,
                request_host,
            )
            .await
        }
        MissingAssetPolicy::Passthrough => {
            match ia_replay::fetch_live(
                &capture.original_url,
                &app.config.wayback.passthrough_hosts,
                max_payload,
            )
            .await
            {
                Ok(live) => {
                    let payload = ia_replay::ReplayPayload {
                        status: live.status,
                        content_type: live.content_type,
                        headers: live.headers,
                        body: live.body,
                        from_warc: false,
                    };
                    let content_type = payload
                        .content_type
                        .clone()
                        .or_else(|| capture.mime.clone())
                        .unwrap_or_else(|| "application/octet-stream".to_string());
                    let essence = essence_of(&content_type);
                    let html = essence == "text/html" || essence == "application/xhtml+xml";
                    if mode == ReplayMode::Frame && html {
                        let origin_info = replay_origin_info(
                            app,
                            &capture.timestamp_14,
                            &capture.original_url,
                            request_host,
                        )
                        .await;
                        let mut view = replay_view_for(
                            &capture,
                            url,
                            requested_timestamp,
                            ia_replay::NearestRelation::Exact,
                            origin_info.as_ref(),
                        );
                        view.payload = true;
                        view.live = true;
                        view.mime = content_type;
                        view.note = Some(
                            "Missing payload: served live under the explicit passthrough policy."
                                .to_string(),
                        );
                        let mut response = render(ReplayTmpl {
                            theme,
                            nav: "web",
                            url: view.url.clone(),
                            requested_timestamp: requested_timestamp.to_string(),
                            capture: Some(view),
                            error: None,
                            years: Vec::new(),
                        });
                        response.headers_mut().insert(
                            header::CONTENT_SECURITY_POLICY,
                            HeaderValue::from_str(&ui_csp_for(origin_info.is_some(), app))
                                .unwrap_or_else(|_| HeaderValue::from_static(CSP)),
                        );
                        response.headers_mut().insert(
                            HeaderName::from_static("x-archive-passthrough"),
                            HeaderValue::from_static("1"),
                        );
                        response.headers_mut().insert(
                            HeaderName::from_static("x-archive-warning"),
                            HeaderValue::from_static(
                                "served from the live web; the capture payload was not archived",
                            ),
                        );
                        return response;
                    }
                    let rewrites_text = html || essence == "text/css";
                    let page_url = Url::parse(&capture.original_url)
                        .unwrap_or_else(|_| Url::parse("http://invalid.local/").expect("url"));
                    let config = match replay_rewrite_config(
                        app,
                        &page_url,
                        rewrite_timestamp,
                        prefix,
                        scripted,
                        token_present,
                    )
                    .await
                    {
                        Ok(config) => config,
                        Err(err) => {
                            tracing::warn!(error = %err, "replay token key unavailable");
                            return error_page(
                                theme,
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "Replay unavailable",
                                "The replay token signing key could not be loaded.",
                            );
                        }
                    };
                    let body = if html {
                        let text = ia_replay::decode_html(&payload.body, Some(&content_type));
                        let rewritten =
                            ia_replay::rewrite_html_with_config(&text, &page_url, &config);
                        Body::from(rewritten)
                    } else if essence == "text/css" {
                        let text = ia_replay::decode_css(&payload.body, Some(&content_type));
                        Body::from(ia_replay::rewrite_css_with_config(
                            &text, &page_url, &config,
                        ))
                    } else {
                        Body::from(payload.body.clone())
                    };
                    let response_type = if rewrites_text {
                        utf8_content_type(&content_type)
                    } else {
                        content_type.clone()
                    };
                    let mut response = payload_response(
                        theme,
                        app,
                        &capture,
                        &payload,
                        ia_replay::NearestRelation::Exact,
                        requested_timestamp,
                        &response_type,
                        mode,
                        &config,
                        replay_csp,
                        body,
                    );
                    response.headers_mut().insert(
                        HeaderName::from_static("x-archive-passthrough"),
                        HeaderValue::from_static("1"),
                    );
                    response.headers_mut().insert(
                        HeaderName::from_static("x-archive-warning"),
                        HeaderValue::from_static(
                            "served from the live web; the capture payload was not archived",
                        ),
                    );
                    response
                }
                Err(err) => {
                    tracing::warn!(error = %err, "live passthrough failed");
                    error_page(
                        theme,
                        StatusCode::BAD_GATEWAY,
                        "Live passthrough failed",
                        "The live URL could not be fetched. Nothing was proxied.",
                    )
                }
            }
        }
        MissingAssetPolicy::FallbackIa => {
            match fallback_ia_payload(app, &capture, max_payload).await {
                Ok(payload) => {
                    let content_type = payload
                        .content_type
                        .clone()
                        .or_else(|| capture.mime.clone())
                        .unwrap_or_else(|| "text/html".to_string());
                    let html = essence_of(&content_type) == "text/html";
                    if mode == ReplayMode::Frame && html {
                        let origin_info = replay_origin_info(
                            app,
                            &capture.timestamp_14,
                            &capture.original_url,
                            request_host,
                        )
                        .await;
                        let mut view = replay_view_for(
                            &capture,
                            url,
                            requested_timestamp,
                            ia_replay::NearestRelation::Exact,
                            origin_info.as_ref(),
                        );
                        view.payload = true;
                        view.mime = content_type;
                        view.note = Some(
                            "Missing payload: recovered from the Internet Archive and cached."
                                .to_string(),
                        );
                        let mut response = render(ReplayTmpl {
                            theme,
                            nav: "web",
                            url: view.url.clone(),
                            requested_timestamp: requested_timestamp.to_string(),
                            capture: Some(view),
                            error: None,
                            years: Vec::new(),
                        });
                        response.headers_mut().insert(
                            header::CONTENT_SECURITY_POLICY,
                            HeaderValue::from_str(&ui_csp_for(origin_info.is_some(), app))
                                .unwrap_or_else(|_| HeaderValue::from_static(CSP)),
                        );
                        response.headers_mut().insert(
                            HeaderName::from_static("x-archive-fallback-ia"),
                            HeaderValue::from_static("1"),
                        );
                        return response;
                    }
                    let page_url = Url::parse(&capture.original_url)
                        .unwrap_or_else(|_| Url::parse("http://invalid.local/").expect("url"));
                    let config = match replay_rewrite_config(
                        app,
                        &page_url,
                        rewrite_timestamp,
                        prefix,
                        scripted,
                        token_present,
                    )
                    .await
                    {
                        Ok(config) => config,
                        Err(err) => {
                            tracing::warn!(error = %err, "replay token key unavailable");
                            return error_page(
                                theme,
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "Replay unavailable",
                                "The replay token signing key could not be loaded.",
                            );
                        }
                    };
                    let body = if html {
                        let text = ia_replay::decode_html(&payload.body, Some(&content_type));
                        Body::from(ia_replay::rewrite_html_with_config(
                            &text, &page_url, &config,
                        ))
                    } else {
                        Body::from(payload.body.clone())
                    };
                    let response_type = if html {
                        utf8_content_type(&content_type)
                    } else {
                        content_type.clone()
                    };
                    let mut response = payload_response(
                        theme,
                        app,
                        &capture,
                        &payload,
                        ia_replay::NearestRelation::Exact,
                        requested_timestamp,
                        &response_type,
                        mode,
                        &config,
                        replay_csp,
                        body,
                    );
                    response.headers_mut().insert(
                        HeaderName::from_static("x-archive-fallback-ia"),
                        HeaderValue::from_static("1"),
                    );
                    response
                }
                Err(err) => {
                    tracing::warn!(error = %err, "Internet Archive fallback failed");
                    replay_missing(
                        app,
                        theme,
                        url,
                        requested_timestamp,
                        Some(capture),
                        format!("The Internet Archive copy could not be fetched: {err}"),
                        request_host,
                    )
                    .await
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn render_replay_frame(
    app: &AppState,
    theme: &'static str,
    requested_url: &str,
    requested_timestamp: &str,
    capture: ia_repo::CaptureRecord,
    relation: ia_replay::NearestRelation,
    content_type: &str,
    payload_bytes: u64,
    request_host: Option<&str>,
) -> Response {
    let origin_info = replay_origin_info(
        app,
        &capture.timestamp_14,
        &capture.original_url,
        request_host,
    )
    .await;
    let mut view = replay_view_for(
        &capture,
        requested_url,
        requested_timestamp,
        relation,
        origin_info.as_ref(),
    );
    view.mime = content_type.to_string();
    let keys = url_key_variants(&capture.original_url);
    if !keys.is_empty()
        && let Ok(rows) = ia_repo::list_for_keys(&app.pool, &keys, 500).await
        && let Some(index) = rows
            .iter()
            .position(|row| row.timestamp_14 == capture.timestamp_14)
    {
        view.previous = replay_nav(index.checked_sub(1).and_then(|i| rows.get(i)), &view.url);
        view.next = replay_nav(rows.get(index + 1), &view.url);
    }
    view.note = Some(format!(
        "{} · {} bytes",
        if view.nearest {
            "nearest capture after the requested timestamp"
        } else {
            "capture resolved by nearest-timestamp lookup"
        },
        payload_bytes
    ));
    let mut response = render(ReplayTmpl {
        theme,
        nav: "web",
        url: view.url.clone(),
        requested_timestamp: requested_timestamp.to_string(),
        capture: Some(view),
        error: None,
        years: Vec::new(),
    });
    for (name, value) in capture_headers(app, &capture, relation, requested_timestamp) {
        response.headers_mut().insert(name, value);
    }
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_str(&ui_csp_for(origin_info.is_some(), app))
            .unwrap_or_else(|_| HeaderValue::from_static(CSP)),
    );
    response
}

/// Serve the replay-origin runtime shim (`/__lw/replay.js`).
pub async fn replay_shim(origin: Option<Extension<ReplayOrigin>>) -> Response {
    if origin.is_none() {
        return error_page(
            "light",
            StatusCode::NOT_FOUND,
            "Not found",
            "The replay shim is only served by the replay origin.",
        );
    }
    let Some(file) = asset("replay.js") else {
        return error_page(
            "light",
            StatusCode::NOT_FOUND,
            "Replay shim missing",
            "The embedded replay.js asset was not built into this binary.",
        );
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/javascript; charset=utf-8"),
        )
        .header(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=0, must-revalidate"),
        )
        .body(Body::from(file.data.into_owned()))
        .unwrap_or_else(|_| {
            error_page(
                "light",
                StatusCode::INTERNAL_SERVER_ERROR,
                "Replay shim failed",
                "The replay shim response could not be built.",
            )
        })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

struct ReplayReferer {
    prefix: String,
    timestamp: String,
    suffix: &'static str,
    original_url: String,
}

fn parse_replay_referer(path: &str) -> Option<ReplayReferer> {
    let (prefix, rest) = if let Some(rest) = path.strip_prefix("/r/") {
        let (token, rest) = rest.split_once('/')?;
        if token.is_empty() {
            return None;
        }
        (format!("/r/{token}/"), rest)
    } else {
        let rest = path.strip_prefix("/web/")?;
        ("/web/".to_string(), rest)
    };
    let (segment, encoded) = rest.split_once('/')?;
    let (raw_timestamp, mode) = split_replay_segment(segment);
    if raw_timestamp.len() != 14 || !raw_timestamp.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let original_url = percent_decode(encoded);
    if !(original_url.starts_with("http://") || original_url.starts_with("https://")) {
        return None;
    }
    Some(ReplayReferer {
        prefix,
        timestamp: raw_timestamp,
        suffix: mode.suffix(),
        original_url,
    })
}

/// On the replay origin, an unmatched root-relative path (for example
/// `/api/data.json` fetched by archived JavaScript) becomes a 307 to the
/// replay URL for the same timestamp and archived origin, derived from the
/// Referer.
pub async fn replay_fallback(headers: HeaderMap, uri: axum::http::Uri) -> Response {
    let path = uri.path();
    if !path.starts_with('/') || path.starts_with("//") {
        return error_page(
            "light",
            StatusCode::NOT_FOUND,
            "Not found",
            "The replay origin only serves archived replay paths.",
        );
    }
    let Some(referer) = headers
        .get(header::REFERER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| Url::parse(value).ok())
        .and_then(|url| parse_replay_referer(url.path()))
    else {
        return error_page(
            "light",
            StatusCode::NOT_FOUND,
            "Not found",
            "The replay origin only serves archived replay paths.",
        );
    };
    let Some(original) = Url::parse(&referer.original_url).ok() else {
        return error_page(
            "light",
            StatusCode::NOT_FOUND,
            "Not found",
            "The referring archived URL could not be resolved.",
        );
    };
    let origin = original.origin().ascii_serialization();
    if origin == "null" {
        return error_page(
            "light",
            StatusCode::NOT_FOUND,
            "Not found",
            "The referring archived URL has no origin.",
        );
    }
    let path_and_query = uri.path_and_query().map(|pq| pq.as_str()).unwrap_or("/");
    let target = format!("{origin}{path_and_query}");
    let location = format!(
        "{}{}{}/{}",
        referer.prefix,
        referer.timestamp,
        referer.suffix,
        ia_replay::encode_original_url(&target)
    );
    match Response::builder()
        .status(StatusCode::TEMPORARY_REDIRECT)
        .header(header::LOCATION, location)
        .body(Body::empty())
    {
        Ok(response) => response,
        Err(_) => error_page(
            "light",
            StatusCode::BAD_GATEWAY,
            "Replay redirect failed",
            "The derived replay URL could not be serialised.",
        ),
    }
}

#[derive(Template)]
#[template(path = "reader/timemap.html")]
struct TimemapTmpl {
    theme: &'static str,
    nav: &'static str,
    view: WebView,
}

async fn timemap(
    Extension(Theme(theme)): Extension<Theme>,
    app: Option<Extension<Arc<AppState>>>,
    Path(url): Path<String>,
    headers: HeaderMap,
) -> Response {
    let wants_link_format = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .to_ascii_lowercase()
                .contains("application/link-format")
        });
    if wants_link_format {
        let Some(Extension(app)) = app else {
            return error_page(
                theme,
                StatusCode::SERVICE_UNAVAILABLE,
                "TimeMap unavailable",
                "No capture database is attached to this UI shard.",
            );
        };
        let keys = url_key_variants(&url);
        let rows = if keys.is_empty() {
            Vec::new()
        } else {
            ia_repo::list_for_keys(&app.pool, &keys, 5000)
                .await
                .unwrap_or_default()
        };
        let original = rows
            .first()
            .map(|row| row.original_url.clone())
            .unwrap_or_else(|| url.clone());
        let captures: Vec<(String, String)> = rows
            .iter()
            .map(|row| {
                (
                    row.timestamp_14.clone(),
                    ia_replay::replay_path(&row.timestamp_14, &row.original_url),
                )
            })
            .collect();
        let timegate = format!(
            "/web/timegate/{}",
            ia_replay::encode_original_url(&original)
        );
        let body = ia_replay::link_format_timemap(&original, &timegate, &captures);
        return Response::builder()
            .status(StatusCode::OK)
            .header(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/link-format; charset=utf-8"),
            )
            .header(header::VARY, HeaderValue::from_static("Accept"))
            .body(Body::from(body))
            .unwrap_or_else(|_| {
                error_page(
                    theme,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "TimeMap failed",
                    "Could not serialise the TimeMap.",
                )
            });
    }
    let view = load_web_view(app.as_ref().map(|Extension(app)| app), &url).await;
    render(TimemapTmpl {
        theme,
        nav: "web",
        view,
    })
}

async fn timegate(
    Extension(Theme(theme)): Extension<Theme>,
    app: Option<Extension<Arc<AppState>>>,
    Path(url): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(Extension(app)) = app else {
        return error_page(
            theme,
            StatusCode::SERVICE_UNAVAILABLE,
            "TimeGate unavailable",
            "No capture database is attached to this UI shard.",
        );
    };
    let keys = url_key_variants(&url);
    if keys.is_empty() {
        return error_page(
            theme,
            StatusCode::BAD_REQUEST,
            "Not a replayable URL",
            "The TimeGate only accepts http(s) URLs.",
        );
    }
    let requested = headers
        .get("accept-datetime")
        .and_then(|value| value.to_str().ok())
        .and_then(ia_replay::parse_accept_datetime)
        .unwrap_or_else(|| "99999999999999".to_string());
    let Some(capture) = ia_repo::nearest(&app.pool, &keys, &requested)
        .await
        .unwrap_or_default()
    else {
        return replay_missing(
            &app,
            theme,
            &url,
            &requested,
            None,
            format!("No capture of {url} is indexed."),
            None,
        )
        .await;
    };
    let location = ia_replay::replay_path(&capture.timestamp_14, &capture.original_url);
    let base = app.config.server.base_url.trim_end_matches('/');
    let encoded = ia_replay::encode_original_url(&capture.original_url);
    let timemap = format!(
        "<{base}/web/timemap/{encoded}>; rel=\"timemap\"; type=\"application/link-format\""
    );
    let mut builder = Response::builder()
        .status(StatusCode::FOUND)
        .header(header::LOCATION, location)
        .header(header::VARY, HeaderValue::from_static("Accept-Datetime"));
    if let Some(date) = ia_replay::http_date(&capture.timestamp_14)
        && let Some(value) = safe_header(&date)
    {
        builder = builder.header("memento-datetime", value);
    }
    if let Some(value) = safe_header(&timemap) {
        builder = builder.header(header::LINK, value);
    }
    builder.body(Body::empty()).unwrap_or_else(|_| {
        error_page(
            theme,
            StatusCode::INTERNAL_SERVER_ERROR,
            "TimeGate failed",
            "Could not build the redirect.",
        )
    })
}

#[derive(Debug, Clone, Default)]
struct IaFileView {
    name: String,
    size: String,
    checksum: String,
}

#[derive(Debug, Clone, Default)]
struct IaPanel {
    identifier: String,
    title: String,
    files: Vec<IaFileView>,
    file_count: usize,
    total_bytes: String,
    skipped: usize,
    error: Option<String>,
    enqueued: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct IngestQuery {
    source: Option<String>,
    item: Option<String>,
    collection: Option<String>,
    files: Option<String>,
    enqueued: Option<String>,
    error: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct WarcResultView {
    filename: String,
    item_id: String,
    records: usize,
    responses: usize,
    collection: String,
    tags: String,
}

#[derive(Template)]
#[template(path = "content/ingest.html")]
struct IngestTmpl {
    theme: &'static str,
    nav: &'static str,
    active: &'static str,
    torrents_enabled: bool,
    is_admin: bool,
    collections: Vec<crate::view::CollectionView>,
    max_bytes: u64,
    max_bytes_label: String,
    chunk_size: u64,
    chunk_size_label: String,
    error: Option<String>,
    warc_filename: String,
    warc_collection: String,
    warc_tags: String,
    warc_result: Option<WarcResultView>,
    warc_error: Option<String>,
    ia_panel: Option<IaPanel>,
    ia_collection: String,
    torrent_magnet: String,
    torrent_identifier: String,
    torrent_error: Option<String>,
}

async fn torrents_enabled(app: Option<&Arc<AppState>>) -> bool {
    match app {
        Some(app) => gate::effective_torrents(&app.pool, &app.config).await,
        None => false,
    }
}

async fn base_ingest_tmpl(
    theme: &'static str,
    active: &'static str,
    app: Option<&Arc<AppState>>,
    access: Access,
    is_admin: bool,
) -> IngestTmpl {
    let max_bytes = app
        .map(|app| app.config.uploads.max_direct_bytes)
        .unwrap_or(8 * 1024 * 1024);
    let chunk_size = app
        .map(|app| app.config.uploads.chunk_size_bytes)
        .unwrap_or(4 * 1024 * 1024);
    IngestTmpl {
        theme,
        nav: "ingest",
        active,
        torrents_enabled: torrents_enabled(app).await,
        is_admin,
        collections: files_collections(app, access).await,
        max_bytes,
        max_bytes_label: crate::view::format_bytes(i64::try_from(max_bytes).unwrap_or(i64::MAX)),
        chunk_size,
        chunk_size_label: crate::view::format_bytes(i64::try_from(chunk_size).unwrap_or(i64::MAX)),
        error: None,
        warc_filename: String::new(),
        warc_collection: String::new(),
        warc_tags: String::new(),
        warc_result: None,
        warc_error: None,
        ia_panel: None,
        ia_collection: String::new(),
        torrent_magnet: String::new(),
        torrent_identifier: String::new(),
        torrent_error: None,
    }
}

fn render_ingest(page: IngestTmpl, status: StatusCode) -> Response {
    let mut response = render(page);
    *response.status_mut() = status;
    response
}

fn source_redirect(source: &str, query: Option<String>) -> Response {
    let target = match query {
        Some(query) if !query.is_empty() => format!("/ingest?source={source}&{query}"),
        _ => format!("/ingest?source={source}"),
    };
    Redirect::to(&target).into_response()
}

async fn ingest(
    Extension(Theme(theme)): Extension<Theme>,
    app: Option<Extension<Arc<AppState>>>,
    Viewer(access): Viewer,
    Caller(principal): Caller,
    Query(query): Query<IngestQuery>,
) -> Response {
    let app_ref = app.as_ref().map(|Extension(app)| app);
    let active = match query.source.as_deref().unwrap_or("files") {
        "warc" => "warc",
        "ia" => "ia",
        "torrent" => "torrent",
        _ => "files",
    };
    if active == "torrent" && !torrents_enabled(app_ref).await {
        return Redirect::to("/torrents/setup").into_response();
    }
    let mut page = base_ingest_tmpl(theme, active, app_ref, access, principal.is_admin()).await;
    if active == "ia" {
        let collection = query.collection.clone().unwrap_or_default();
        page.ia_collection = collection.clone();
        let wants_panel = query.item.is_some() || query.error.is_some() || query.enqueued.is_some();
        if let (Some(app), true) = (app_ref, wants_panel) {
            let item = query.item.as_deref().unwrap_or_default().trim();
            let files = query.files.clone().unwrap_or_default();
            let mut view = IaPanel {
                identifier: item.to_string(),
                enqueued: query.enqueued.clone(),
                error: query.error.clone(),
                ..IaPanel::default()
            };
            if !item.is_empty() {
                match IaService::from_ingest(app.ingest.clone()) {
                    Ok(service) => {
                        let request = ItemRequest {
                            identifier: item.to_string(),
                            file_globs: files
                                .split(',')
                                .map(str::trim)
                                .filter(|part| !part.is_empty())
                                .map(str::to_string)
                                .collect(),
                            collection: (!collection.trim().is_empty())
                                .then_some(collection.clone()),
                            tags: Vec::new(),
                        };
                        match service.plan(&request).await {
                            Ok(plan) => {
                                view.title = plan.title;
                                view.file_count = plan.file_count;
                                view.total_bytes = crate::view::format_bytes(
                                    i64::try_from(plan.total_bytes).unwrap_or(i64::MAX),
                                );
                                view.skipped = plan.skipped;
                                view.files = plan
                                    .files
                                    .into_iter()
                                    .map(|file| IaFileView {
                                        name: file.name,
                                        size: crate::view::format_bytes(
                                            i64::try_from(file.size).unwrap_or(i64::MAX),
                                        ),
                                        checksum: file.checksum,
                                    })
                                    .collect();
                            }
                            Err(err) => view.error = Some(err.to_string()),
                        }
                    }
                    Err(err) => view.error = Some(err.to_string()),
                }
            }
            page.ia_panel = Some(view);
        }
    }
    render_ingest(page, StatusCode::OK)
}

async fn ingest_ia_redirect(RawQuery(query): RawQuery) -> Response {
    source_redirect("ia", query)
}

async fn ingest_warc_redirect(RawQuery(query): RawQuery) -> Response {
    source_redirect("warc", query)
}

async fn ingest_folder_redirect() -> Response {
    source_redirect("files", None)
}

#[derive(Debug, Deserialize, Default)]
struct IaEnqueueForm {
    item: String,
    #[serde(default)]
    collection: String,
    #[serde(default)]
    files: String,
    #[serde(default)]
    tags: String,
}

async fn ingest_enqueue(
    app: Option<Extension<Arc<AppState>>>,
    Form(form): Form<IaEnqueueForm>,
) -> Response {
    let identifier = form.item.trim().to_string();
    if identifier.is_empty() {
        return Redirect::to("/ingest?source=ia&error=An+identifier+is+required").into_response();
    }
    let Some(app) = app.map(|Extension(app)| app) else {
        return Redirect::to("/ingest?source=ia&error=The+job+queue+is+not+attached")
            .into_response();
    };
    let Some(queue) = &app.jobs else {
        return Redirect::to("/ingest?source=ia&error=The+job+queue+is+not+running")
            .into_response();
    };
    let request = ItemRequest {
        identifier: identifier.clone(),
        file_globs: form
            .files
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect(),
        collection: Some(form.collection.clone()).filter(|value| !value.trim().is_empty()),
        tags: form
            .tags
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect(),
    };
    let payload = match serde_json::to_value(&request) {
        Ok(payload) => payload,
        Err(err) => {
            return Redirect::to(&format!(
                "/ingest?source=ia&error={}",
                urlencode(&err.to_string())
            ))
            .into_response();
        }
    };
    match queue
        .enqueue(localwayback_ia::IA_ITEM_INGEST, &payload, 20)
        .await
    {
        Ok(job) => Redirect::to(&format!(
            "/ingest?source=ia&item={}&collection={}&files={}&enqueued={}",
            urlencode(&identifier),
            urlencode(&form.collection),
            urlencode(&form.files),
            urlencode(&job)
        ))
        .into_response(),
        Err(err) => Redirect::to(&format!(
            "/ingest?source=ia&error={}",
            urlencode(&err.to_string())
        ))
        .into_response(),
    }
}

/// A WARC is capped at the smaller of the configured upload limit and 8 GiB.
const WARC_UPLOAD_CAP: u64 = 8 * 1024 * 1024 * 1024;

#[allow(clippy::too_many_arguments)]
async fn render_warc_source(
    theme: &'static str,
    app: Option<&Arc<AppState>>,
    access: Access,
    is_admin: bool,
    status: StatusCode,
    filename: String,
    collection: String,
    tags: String,
    result: Option<WarcResultView>,
    error: Option<String>,
) -> Response {
    let mut page = base_ingest_tmpl(theme, "warc", app, access, is_admin).await;
    page.warc_filename = filename;
    page.warc_collection = collection;
    page.warc_tags = tags;
    page.warc_result = result;
    page.warc_error = error;
    render_ingest(page, status)
}

async fn import_staged_warc(
    app: &AppState,
    path: &FsPath,
    filename: &str,
    collection: &str,
    tags: &[String],
) -> Result<localwayback_ia::WarcReport, crate::upload::UploadFailure> {
    localwayback_ia::validate_warc_file(path, filename).map_err(|message| {
        crate::upload::UploadFailure::new(StatusCode::UNPROCESSABLE_ENTITY, message)
    })?;
    let service = IaService::from_ingest(app.ingest.clone()).map_err(|err| {
        tracing::error!(error = %err, "could not build the IA service for WARC import");
        crate::upload::UploadFailure::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not prepare the WARC importer",
        )
    })?;
    let collection = Some(collection.trim()).filter(|value| !value.is_empty());
    service
        .import_warc(path, filename, collection, tags)
        .await
        .map_err(|err| {
            crate::upload::UploadFailure::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("the WARC could not be imported: {err}"),
            )
        })
}

async fn ingest_warc_upload(
    Extension(Theme(theme)): Extension<Theme>,
    app: Option<Extension<Arc<AppState>>>,
    Viewer(access): Viewer,
    Caller(principal): Caller,
    mut multipart: Multipart,
) -> Response {
    let is_admin = principal.is_admin();
    let app = app.map(|Extension(app)| app);
    let Some(app) = app else {
        return render_warc_source(
            theme,
            None,
            access,
            is_admin,
            StatusCode::SERVICE_UNAVAILABLE,
            String::new(),
            String::new(),
            String::new(),
            None,
            Some("No archive service is attached to this UI shard.".to_string()),
        )
        .await;
    };
    let directory = app.data_dir.join("tmp").join("warc");
    let limit = app
        .ingest
        .uploads_config()
        .max_upload_bytes
        .min(WARC_UPLOAD_CAP);
    let mut staged: Option<crate::upload::StagedUpload> = None;
    let mut collection = String::new();
    let mut tags_input = String::new();

    loop {
        let mut field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(err) => {
                let filename = staged
                    .as_ref()
                    .map(|staged| staged.filename.clone())
                    .unwrap_or_default();
                if let Some(staged) = staged.as_ref() {
                    let _ = tokio::fs::remove_file(&staged.path).await;
                }
                return render_warc_source(
                    theme,
                    Some(&app),
                    access,
                    is_admin,
                    StatusCode::BAD_REQUEST,
                    filename,
                    collection,
                    tags_input,
                    None,
                    Some(format!("malformed multipart body: {err}")),
                )
                .await;
            }
        };
        let name = field.name().unwrap_or_default().to_string();
        match name.as_str() {
            "file" => {
                let next =
                    match crate::upload::stage_file_field(&mut field, &directory, limit).await {
                        Ok(staged) => staged,
                        Err(err) => {
                            if let Some(staged) = staged.as_ref() {
                                let _ = tokio::fs::remove_file(&staged.path).await;
                            }
                            return render_warc_source(
                                theme,
                                Some(&app),
                                access,
                                is_admin,
                                err.status,
                                String::new(),
                                collection,
                                tags_input,
                                None,
                                Some(err.message),
                            )
                            .await;
                        }
                    };
                if let Some(old) = staged.replace(next) {
                    let _ = tokio::fs::remove_file(&old.path).await;
                }
            }
            "collection" => collection = field.text().await.unwrap_or_default(),
            "tags" => tags_input = field.text().await.unwrap_or_default(),
            _ => {
                let _ = field.bytes().await;
            }
        }
    }

    let Some(staged) = staged else {
        return render_warc_source(
            theme,
            Some(&app),
            access,
            is_admin,
            StatusCode::BAD_REQUEST,
            String::new(),
            collection,
            tags_input,
            None,
            Some("choose a .warc or .warc.gz file to upload".to_string()),
        )
        .await;
    };
    let tags: Vec<String> = tags_input
        .split(',')
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .map(str::to_string)
        .collect();
    let outcome =
        import_staged_warc(&app, &staged.path, &staged.filename, &collection, &tags).await;
    let _ = tokio::fs::remove_file(&staged.path).await;

    match outcome {
        Ok(report) => {
            render_warc_source(
                theme,
                Some(&app),
                access,
                is_admin,
                StatusCode::OK,
                staged.filename.clone(),
                collection.clone(),
                tags_input.clone(),
                Some(WarcResultView {
                    filename: report.filename,
                    item_id: report.item_id,
                    records: report.records,
                    responses: report.responses,
                    collection,
                    tags: tags_input,
                }),
                None,
            )
            .await
        }
        Err(err) => {
            render_warc_source(
                theme,
                Some(&app),
                access,
                is_admin,
                err.status,
                staged.filename,
                collection,
                tags_input,
                None,
                Some(err.message),
            )
            .await
        }
    }
}

async fn files_collections(
    app: Option<&Arc<AppState>>,
    access: Access,
) -> Vec<crate::view::CollectionView> {
    let Some(app) = app else {
        return Vec::new();
    };
    match collections::list_with_counts(&app.pool, access).await {
        Ok(rows) => rows
            .iter()
            .map(crate::view::CollectionView::from_summary)
            .collect(),
        Err(err) => {
            tracing::error!(error = %err, "could not list collections for ingest files page");
            Vec::new()
        }
    }
}

async fn ingest_files_redirect() -> Response {
    Redirect::to("/upload").into_response()
}

#[allow(clippy::too_many_arguments)]
async fn render_torrent_source(
    theme: &'static str,
    app: Option<&Arc<AppState>>,
    access: Access,
    is_admin: bool,
    status: StatusCode,
    magnet: String,
    identifier: String,
    error: Option<String>,
) -> Response {
    let mut page = base_ingest_tmpl(theme, "torrent", app, access, is_admin).await;
    page.torrent_magnet = magnet;
    page.torrent_identifier = identifier;
    page.torrent_error = error;
    render_ingest(page, status)
}

async fn ingest_torrent_page(app: Option<Extension<Arc<AppState>>>) -> Response {
    let Some(Extension(app)) = app else {
        return Redirect::to("/torrents/setup").into_response();
    };
    if !torrents_enabled(Some(&app)).await {
        return Redirect::to("/torrents/setup").into_response();
    }
    source_redirect("torrent", None)
}

async fn ingest_torrent_upload(
    Extension(Theme(theme)): Extension<Theme>,
    app: Option<Extension<Arc<AppState>>>,
    Viewer(access): Viewer,
    Caller(principal): Caller,
    mut multipart: Multipart,
) -> Response {
    let is_admin = principal.is_admin();
    let app = app.map(|Extension(app)| app);
    let Some(app) = app else {
        return Redirect::to("/torrents/setup").into_response();
    };
    if !torrents_enabled(Some(&app)).await {
        return Redirect::to("/torrents/setup").into_response();
    }
    let mut magnet = String::new();
    let mut identifier = String::new();
    let mut torrent: Option<(String, Vec<u8>)> = None;

    while let Some(field) = match multipart.next_field().await {
        Ok(field) => field,
        Err(err) => {
            return render_torrent_source(
                theme,
                Some(&app),
                access,
                is_admin,
                StatusCode::BAD_REQUEST,
                magnet,
                identifier,
                Some(format!("malformed multipart body: {err}")),
            )
            .await;
        }
    } {
        let name = field.name().unwrap_or_default().to_string();
        match name.as_str() {
            "magnet" => magnet = field.text().await.unwrap_or_default(),
            "identifier" => identifier = field.text().await.unwrap_or_default(),
            "torrent" => {
                let filename = field.file_name().unwrap_or("upload.torrent").to_string();
                match field.bytes().await {
                    Ok(bytes) if bytes.len() > MAX_TORRENT_BYTES => {
                        return render_torrent_source(
                            theme,
                            Some(&app),
                            access,
                            is_admin,
                            StatusCode::PAYLOAD_TOO_LARGE,
                            magnet,
                            identifier,
                            Some(format!(
                                ".torrent metadata must be at most {} bytes",
                                MAX_TORRENT_BYTES
                            )),
                        )
                        .await;
                    }
                    Ok(bytes) if bytes.is_empty() => {}
                    Ok(bytes) => torrent = Some((filename, bytes.to_vec())),
                    Err(err) => {
                        return render_torrent_source(
                            theme,
                            Some(&app),
                            access,
                            is_admin,
                            StatusCode::BAD_REQUEST,
                            magnet,
                            identifier,
                            Some(format!("could not read the .torrent file: {err}")),
                        )
                        .await;
                    }
                }
            }
            _ => {
                let _ = field.bytes().await;
            }
        }
    }

    let service = TorrentService::new(app.pool.clone(), app.ingest.clone());
    let result = if let Some((filename, bytes)) = torrent {
        service
            .add_bytes(bytes, &filename, SourceSpec::upload(filename.clone()), "ui")
            .await
    } else if !magnet.trim().is_empty() {
        service.add_magnet(magnet.trim()).await
    } else if !identifier.trim().is_empty() {
        service.add_ia(identifier.trim()).await
    } else {
        return render_torrent_source(
            theme,
            Some(&app),
            access,
            is_admin,
            StatusCode::BAD_REQUEST,
            magnet,
            identifier,
            Some("enter a magnet link, an IA identifier, or choose a .torrent file".to_string()),
        )
        .await;
    };

    match result {
        Ok(result) => Redirect::to(&format!("/torrents/{}", result.info_hash)).into_response(),
        Err(err) => {
            render_torrent_source(
                theme,
                Some(&app),
                access,
                is_admin,
                StatusCode::UNPROCESSABLE_ENTITY,
                magnet,
                identifier,
                Some(err.to_string()),
            )
            .await
        }
    }
}

pub(crate) fn urlencode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

#[derive(Template)]
#[template(path = "content/not_found.html")]
struct NotFoundTmpl {
    theme: &'static str,
    nav: &'static str,
    heading: &'static str,
    detail: &'static str,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_frame_src_replaces_existing_directive_and_appends_when_missing() {
        assert_eq!(
            merge_frame_src("default-src 'self'; frame-src 'self'", "http://replay:8421"),
            "default-src 'self'; frame-src http://replay:8421"
        );
        assert_eq!(
            merge_frame_src("default-src 'self'", "http://replay:8421"),
            "default-src 'self'; frame-src http://replay:8421"
        );
    }

    #[test]
    fn upstream_links_strip_credentials() {
        let upstream = "https://user:tok@github.com/o/r.git";
        assert_eq!(
            upstream_pr_link(upstream, 7),
            (
                "https://github.com/o/r/pull/7".to_string(),
                "Original on GitHub".to_string()
            )
        );
        assert_eq!(sanitized_upstream(upstream), "https://github.com/o/r");
        assert!(!sanitized_upstream(upstream).contains("tok"));
        assert_eq!(
            upstream_pr_link("https://gitlab.com/o/r.git", 2).0,
            "https://gitlab.com/o/r/-/merge_requests/2"
        );
        assert_eq!(
            upstream_pr_link("https://gitea.example/o/r", 3).0,
            "https://gitea.example/o/r/pulls/3"
        );
        assert_eq!(
            upstream_pr_link("git@github.com:o/r.git", 4),
            (String::new(), String::new())
        );
    }
}
