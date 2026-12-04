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
    body::Body,
    extract::{Extension, Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use localwayback_app::AppState;
use localwayback_core::repos::replicas;
use localwayback_git::{browse, store as git_store};
use rust_embed::RustEmbed;
use tokio_util::io::ReaderStream;
use tower_http::set_header::SetResponseHeaderLayer;

use serde::Serialize;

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
    app: Option<Arc<AppState>>,
}

impl ContentState {
    fn fixtures() -> Self {
        Self {
            data: fixture_data::state(),
            app: None,
        }
    }

    fn live(app: Arc<AppState>) -> Self {
        Self {
            data: fixture_data::state(),
            app: Some(app),
        }
    }

    fn app(&self) -> Option<&Arc<AppState>> {
        self.app.as_ref()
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

/// Build the fixture-backed content router (used by the shard's own tests).
pub fn router() -> Router {
    with_state(Arc::new(ContentState::fixtures()))
}

/// Build the content router against real archive data.
pub fn router_with_state(app: Arc<AppState>) -> Router {
    with_state(Arc::new(ContentState::live(app)))
}

fn with_state(state: Arc<ContentState>) -> Router {
    Router::new()
        .route("/git", get(git_index))
        .route("/git/{source}/{owner}/{repo}", get(git_repo))
        .route(
            "/git/{source}/{owner}/{repo}/issues/{number}",
            get(git_issue),
        )
        .route("/git/{source}/{owner}/{repo}/pulls/{number}", get(git_pull))
        .route("/git/{source}/{owner}/{repo}/releases", get(git_releases))
        .route("/git/{source}/{owner}/{repo}/wiki/{page}", get(git_wiki))
        .route(
            "/git/{source}/{owner}/{repo}/attachments/{id}",
            get(git_attachment),
        )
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

// ------------------------------------------------------------ live git views
//
// These owned structs mirror the fixture shapes field-for-field so the same
// templates render both sources.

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
    has_diff: bool,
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
    wiki: u32,
}

#[derive(Serialize)]
struct LiveGitRepo {
    source: String,
    owner: String,
    repo: String,
    description: String,
    language: String,
    licence: String,
    stars: String,
    branches: String,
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
    readme_code: String,
    readme_note: String,
    readme_issue: String,
    threads: Vec<LiveThreadRow>,
    commits: Vec<LiveCommitRow>,
    replicas: Vec<LiveReplica>,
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
}

#[derive(Template)]
#[template(path = "content/git_repo.html")]
struct LiveGitRepoTmpl<'a> {
    theme: &'static str,
    nav: &'static str,
    repo: &'a LiveGitRepo,
}

#[derive(serde::Serialize)]
struct GitIndexRow {
    source_name: String,
    source_kind: String,
    owner: String,
    name: String,
    description: String,
    head: String,
    last_fetch: Option<i64>,
}

#[derive(Template)]
#[template(path = "content/git_index.html")]
struct GitIndexTmpl<'a> {
    theme: &'static str,
    nav: &'static str,
    repos: &'a [GitIndexRow],
}

async fn git_index(
    State(state): State<Arc<ContentState>>,
    Extension(Theme(theme)): Extension<Theme>,
) -> Response {
    let mut rows = Vec::new();
    if let Some(app) = state.app() {
        if let Ok(repos) = git_store::list_repos(&app.pool).await {
            rows = repos
                .into_iter()
                .map(|repo| GitIndexRow {
                    source_name: repo.source_name,
                    source_kind: repo.source_kind,
                    owner: repo.owner,
                    name: repo.name,
                    description: repo.description.unwrap_or_default(),
                    head: repo
                        .last_commit_sha
                        .map(|sha| sha.chars().take(8).collect())
                        .unwrap_or_default(),
                    last_fetch: repo.last_fetch_at,
                })
                .collect();
        }
    }
    render(GitIndexTmpl {
        theme,
        nav: "git",
        repos: &rows,
    })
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

#[derive(Template)]
#[template(path = "content/git_placeholder.html")]
struct GitPlaceholderTmpl {
    theme: &'static str,
    nav: &'static str,
    owner: String,
    repo: String,
    source: String,
    heading: &'static str,
    detail: &'static str,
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

async fn find_repo(
    state: &ContentState,
    source: &str,
    owner: &str,
    repo: &str,
) -> Option<(Arc<AppState>, localwayback_git::GitRepoRecord)> {
    let app = state.app()?.clone();
    let source = git_store::source_by_name(&app.pool, source).await.ok()??;
    let record = git_store::repo_by_path(&app.pool, &source.id, owner, repo)
        .await
        .ok()??;
    Some((app, record))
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
                    has_diff: true,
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
    let threads = git_store::all_threads(&app.pool, &record.id)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|thread| {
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
        })
        .collect::<Vec<_>>();
    let mut replicas = Vec::new();
    if let Some(hash) = latest.and_then(|snapshot| snapshot.bundle_blob_hash.as_deref()) {
        for replica in replicas::list_for_blob(&app.pool, hash)
            .await
            .unwrap_or_default()
        {
            replicas.push(LiveReplica {
                tier: replica.tier,
                icon: "icon".to_string(),
                verified_at: fmt_ms(replica.verified_at, MINUTE),
            });
        }
    }
    let readme = browse_data
        .as_ref()
        .and_then(|data| data.readme.clone())
        .unwrap_or_default();
    let view = LiveGitRepo {
        source: record.source_name.clone(),
        owner: record.owner.clone(),
        repo: record.name.clone(),
        description: record.description.clone().unwrap_or_default(),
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
            releases: 0,
            wiki: 0,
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
        readme_code: readme,
        readme_note: String::new(),
        readme_issue: String::new(),
        threads,
        commits,
        replicas,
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
            record.upstream_url.trim_end_matches(".git"),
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
            kind: if event.kind == "body" {
                "comment".to_string()
            } else {
                "comment".to_string()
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
            body: event.body_md.clone().unwrap_or_default(),
            status_kind: String::new(),
            status_label: String::new(),
            attach_name: String::new(),
            attach_size: String::new(),
        });
    }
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
    };
    render(LivePullTmpl {
        theme,
        nav: "git",
        pull: &view,
    })
}

async fn git_placeholder(
    app: Arc<AppState>,
    theme: &'static str,
    source: &str,
    owner: &str,
    repo: &str,
    heading: &'static str,
    detail: &'static str,
) -> Response {
    if find_repo(&ContentState::live(app.clone()), source, owner, repo)
        .await
        .is_none()
    {
        return not_found(
            theme,
            "Repository not archived",
            "There is no snapshot for this repository in the archive.",
        );
    }
    render(GitPlaceholderTmpl {
        theme,
        nav: "git",
        owner: owner.to_string(),
        repo: repo.to_string(),
        source: source.to_string(),
        heading,
        detail,
    })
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
                        attachment.filename.replace('"', "_")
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
    if state.app().is_some() {
        return git_repo_live(&state, theme, &source, &owner, &repo).await;
    }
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
    if state.app().is_some() {
        return git_issue_live(&state, theme, &source, &owner, &repo, &number).await;
    }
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
    if state.app().is_some() {
        return git_pull_live(&state, theme, &source, &owner, &repo, &number).await;
    }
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
    if let Some(app) = state.app() {
        return git_placeholder(
            app.clone(),
            theme,
            &source,
            &owner,
            &repo,
            "Releases",
            "Release metadata and assets are not implemented yet.",
        )
        .await;
    }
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
    if let Some(app) = state.app() {
        return git_placeholder(
            app.clone(),
            theme,
            &source,
            &owner,
            &repo,
            "Wiki",
            "Wiki pages are not implemented yet.",
        )
        .await;
    }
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
