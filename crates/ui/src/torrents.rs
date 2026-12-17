//! Reader screens for the real torrent metadata index.
//!
//! No fixture rows, peer list or piece map: this page reports exactly what the
//! `torrents` tables hold, and says "content not archived" when no file bytes
//! have been fetched.

use std::sync::Arc;

use askama::Template;
use axum::Router;
use axum::body::Body;
use axum::extract::{Extension, Form, Path, Query, State};
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use localwayback_app::AppState;
use localwayback_auth::{AuthPrincipal, SINGLE_OPERATOR};
use localwayback_core::repos::items;
use localwayback_torrent::gate::{self, TorrentsStatus};
use localwayback_torrent::model::{TorrentFacets, TorrentFilter, TorrentRecord};
use localwayback_torrent::{DownloadPolicy, dht, repo};
use serde::Deserialize;
use tokio::io::AsyncReadExt;

use crate::routes::{not_found, render};
use crate::view;
use crate::web::theme;

#[derive(Debug, Deserialize)]
pub struct IndexQuery {
    source: Option<String>,
    state: Option<String>,
    kind: Option<String>,
    size: Option<String>,
    theme: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DetailQuery {
    theme: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PolicyForm {
    download_policy: String,
}

#[derive(Debug, Deserialize)]
struct SetupForm {
    #[serde(default)]
    accept: Option<String>,
    #[serde(default)]
    accept_torrents: Option<String>,
    #[serde(default)]
    accept_dht: Option<String>,
    #[serde(default)]
    phrase: String,
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/torrents", get(index))
        .route("/torrents/setup", get(setup).post(accept_setup))
        .route("/torrents/{infohash}", get(detail))
        .route("/torrents/{infohash}/policy", post(set_policy))
        .route("/torrents/{infohash}/torrent", get(download))
        .route(
            "/setup/torrents",
            get(setup_redirect).post(setup_post_redirect),
        )
        .route(
            "/setup/torrents/dht",
            get(setup_redirect).post(setup_post_redirect),
        )
}

#[derive(Template)]
#[template(path = "reader/torrents.html")]
struct TorrentsPage {
    theme: &'static str,
    nav: &'static str,
    active: &'static str,
    tab: &'static str,
    show_admin: bool,
    rows: Vec<TorrentRowView>,
    total_label: String,
    has_rows: bool,
    stats: Vec<StatView>,
    facets: FacetGroups,
    active_source: String,
    active_state: String,
    active_kind: String,
    active_size: String,
}

#[derive(Template)]
#[template(path = "reader/torrent.html")]
struct TorrentPage {
    theme: &'static str,
    nav: &'static str,
    active: &'static str,
    show_admin: bool,
    t: TorrentView,
}

#[derive(Template)]
#[template(path = "reader/torrents_disabled.html")]
struct TorrentsDisabledPage {
    theme: &'static str,
    nav: &'static str,
    active: &'static str,
    show_admin: bool,
    path: String,
}

#[derive(Template)]
#[template(path = "reader/setup_torrents.html")]
struct SetupPage {
    theme: &'static str,
    nav: &'static str,
    active: &'static str,
    tab: &'static str,
    status: TorrentsStatus,
    show_admin: bool,
    torrent_total: String,
    torrent_indexed: String,
    torrent_bytes: String,
    torrents_held: String,
    dht: Option<DhtAdminView>,
    dht_runs: Vec<DhtRunView>,
    blocklist: Vec<DhtBlockView>,
}

struct DhtAdminView {
    nodes: String,
    stale_nodes: String,
    discoveries: String,
    pending: String,
    fetched: String,
    failed: String,
    blocked: String,
    skipped: String,
    observations: String,
    blocklist: String,
    queue_depth: String,
    last_run: String,
}

struct DhtRunView {
    id: String,
    started: String,
    finished: String,
    counters: String,
    stopped: String,
}

struct DhtBlockView {
    hash: String,
    reason: String,
    added: String,
    source: String,
}

struct StatView {
    label: &'static str,
    figure: String,
    note: String,
}

#[derive(Default)]
struct FacetGroups {
    sources: Vec<Facet>,
    states: Vec<Facet>,
    kinds: Vec<Facet>,
}

struct Facet {
    key: String,
    label: String,
    count_label: String,
}

struct TorrentRowView {
    hash: String,
    short: String,
    v2_short: String,
    has_v2: bool,
    name: String,
    source_label: String,
    size: String,
    file_count: String,
    availability_pct: u32,
    availability_label: String,
    state_css: String,
    state_label: String,
    kind_label: String,
}

struct TorrentView {
    hash: String,
    short: String,
    v2: String,
    has_v2: bool,
    name: String,
    source_label: String,
    source_ref: String,
    state_css: String,
    state_label: String,
    kind_label: String,
    size: String,
    file_count: String,
    piece_length: String,
    private: bool,
    is_hybrid: bool,
    created_by: String,
    creation_date: String,
    comment: String,
    first_seen: String,
    last_seen: String,
    indexed: String,
    magnet: String,
    has_torrent: bool,
    torrent_url: String,
    policy: String,
    policies: Vec<PolicyOption>,
    availability_pct: u32,
    availability_label: String,
    bytes_held: String,
    held_files: String,
    nothing_held: bool,
    files: Vec<FileView>,
    trackers: Vec<TrackerView>,
    webseeds: Vec<String>,
    sources: Vec<SourceView>,
}

struct PolicyOption {
    value: String,
    label: String,
    selected: bool,
}

struct FileView {
    idx: i64,
    path: String,
    size: String,
    state_css: String,
    state_label: String,
    download_url: Option<String>,
}

struct TrackerView {
    url: String,
    tier: i64,
    kind: String,
}

struct SourceView {
    kind: String,
    value: String,
    policy: String,
}

fn viewer_is_admin(principal: Option<Extension<AuthPrincipal>>, state: &AppState) -> bool {
    principal
        .map(|Extension(principal)| principal.is_admin())
        .unwrap_or(!state.auth_enabled)
}

fn audit_actor(principal: Option<Extension<AuthPrincipal>>) -> String {
    principal
        .map(|Extension(principal)| principal.actor_name())
        .filter(|actor| !actor.trim().is_empty() && actor != "anonymous")
        .unwrap_or_else(|| SINGLE_OPERATOR.to_string())
}

async fn index(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<AuthPrincipal>>,
    headers: HeaderMap,
    Query(query): Query<IndexQuery>,
) -> Response {
    let show_admin = viewer_is_admin(principal, &state);
    if !gate::effective_torrents(&state.pool, &state.config).await {
        return disabled(&headers, query.theme.as_deref(), "/torrents", show_admin);
    }
    let filter = TorrentFilter {
        source: clean(query.source),
        state: clean(query.state),
        kind: clean(query.kind),
        size: clean(query.size),
    };
    let result: localwayback_torrent::Result<_> = async {
        let rows = repo::list(&state.pool, &filter, 100, 0).await?;
        let total = repo::count(&state.pool, &filter).await?;
        let stats = repo::stats(&state.pool).await?;
        let facets = repo::facets(&state.pool).await?;
        Ok((rows, total, stats, facets))
    }
    .await;
    let (rows, total, stats, facets) = match result {
        Ok(values) => values,
        Err(err) => return internal(err),
    };
    let rows: Vec<TorrentRowView> = rows.iter().map(row_view).collect();
    render(TorrentsPage {
        theme: theme::resolve(&headers, query.theme.as_deref()),
        nav: "torrents",
        active: "torrents",
        tab: "index",
        show_admin,
        has_rows: !rows.is_empty(),
        total_label: view::format_count(total),
        rows,
        stats: vec![
            StatView {
                label: "Torrents indexed",
                figure: view::format_count(stats.torrents),
                note: format!("{} with a file list", view::format_count(stats.with_files)),
            },
            StatView {
                label: "Metadata state",
                figure: view::format_count(stats.indexed),
                note: "state = indexed".to_string(),
            },
            StatView {
                label: "Indexed bytes",
                figure: view::format_bytes(stats.total_bytes),
                note: "sum of file sizes".to_string(),
            },
            StatView {
                label: "Bytes held",
                figure: view::format_bytes(stats.bytes_held),
                note: "verified content only".to_string(),
            },
        ],
        facets: facet_groups(&facets),
        active_source: filter.source.unwrap_or_default(),
        active_state: filter.state.unwrap_or_default(),
        active_kind: filter.kind.unwrap_or_default(),
        active_size: filter.size.unwrap_or_default(),
    })
}

async fn detail(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<AuthPrincipal>>,
    headers: HeaderMap,
    Path(info_hash): Path<String>,
    Query(query): Query<DetailQuery>,
) -> Response {
    let show_admin = viewer_is_admin(principal, &state);
    if !gate::effective_torrents(&state.pool, &state.config).await {
        return disabled(
            &headers,
            query.theme.as_deref(),
            &format!("/torrents/{info_hash}"),
            show_admin,
        );
    }
    let result: localwayback_torrent::Result<_> = async {
        let Some(detail) = repo::detail(&state.pool, &info_hash).await? else {
            return Ok(None);
        };
        let mut item_links = Vec::with_capacity(detail.files.len());
        for file in &detail.files {
            let item_id = match &file.blob_hash {
                Some(blob_hash) => items::find_by_blob(&state.pool, blob_hash)
                    .await?
                    .into_iter()
                    .next()
                    .map(|item| item.id),
                None => None,
            };
            item_links.push(item_id);
        }
        Ok(Some((detail, item_links)))
    }
    .await;
    let (detail, item_links) = match result {
        Ok(Some(values)) => values,
        Ok(None) => {
            return not_found(
                &headers,
                query.theme.as_deref(),
                format!("/torrents/{info_hash}"),
            );
        }
        Err(err) => return internal(err),
    };
    render(TorrentPage {
        theme: theme::resolve(&headers, query.theme.as_deref()),
        nav: "torrents",
        active: "torrents",
        show_admin,
        t: detail_view(&detail, &item_links),
    })
}

async fn set_policy(
    State(state): State<Arc<AppState>>,
    Path(info_hash): Path<String>,
    Form(form): Form<PolicyForm>,
) -> Response {
    if !gate::effective_torrents(&state.pool, &state.config).await {
        return (
            StatusCode::NOT_FOUND,
            "Torrent support is disabled on this instance.\n",
        )
            .into_response();
    }
    let policy: DownloadPolicy = match form.download_policy.parse() {
        Ok(policy) => policy,
        Err(err) => return (StatusCode::UNPROCESSABLE_ENTITY, err.to_string()).into_response(),
    };
    match repo::set_policy(
        &state.pool,
        &info_hash,
        policy.as_str(),
        localwayback_core::ids::now_ms(),
    )
    .await
    {
        Ok(true) => Redirect::to(&format!("/torrents/{info_hash}")).into_response(),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            "No torrent with that info hash is in this archive.",
        )
            .into_response(),
        Err(err) => internal(err),
    }
}

async fn download(State(state): State<Arc<AppState>>, Path(info_hash): Path<String>) -> Response {
    if !gate::effective_torrents(&state.pool, &state.config).await {
        return (
            StatusCode::NOT_FOUND,
            "Torrent support is disabled on this instance.\n",
        )
            .into_response();
    }
    let result: localwayback_torrent::Result<_> = async {
        let Some(torrent) = repo::get(&state.pool, &info_hash).await? else {
            return Ok(None);
        };
        let Some(blob_hash) = torrent.torrent_blob_hash.clone() else {
            return Ok(None);
        };
        let mut reader = state.router.get(&blob_hash, None).await?;
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await?;
        Ok(Some((torrent, bytes)))
    }
    .await;
    let (torrent, bytes) = match result {
        Ok(Some(values)) => values,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                "No archived .torrent for that hash.\n",
            )
                .into_response();
        }
        Err(err) => return internal(err),
    };
    let filename = format!("{}.torrent", torrent.info_hash);
    let length = bytes.len();
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-bittorrent"),
    );
    headers.insert(
        CONTENT_LENGTH,
        HeaderValue::from_str(&length.to_string())
            .unwrap_or_else(|_| HeaderValue::from_static("0")),
    );
    headers.insert(
        CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
            .unwrap_or_else(|_| HeaderValue::from_static("attachment")),
    );
    response
}

async fn setup(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<AuthPrincipal>>,
    headers: HeaderMap,
    Query(query): Query<DetailQuery>,
) -> Response {
    let status = match gate::status(&state.pool, &state.config).await {
        Ok(status) => status,
        Err(err) => return internal(err),
    };
    let is_admin = viewer_is_admin(principal, &state);
    let mut page = SetupPage {
        theme: theme::resolve(&headers, query.theme.as_deref()),
        nav: "torrents",
        active: "torrents",
        tab: "setup",
        status,
        show_admin: is_admin,
        torrent_total: "0".to_string(),
        torrent_indexed: "0".to_string(),
        torrent_bytes: "0 B".to_string(),
        torrents_held: "0 B".to_string(),
        dht: None,
        dht_runs: Vec::new(),
        blocklist: Vec::new(),
    };
    if is_admin && page.status.effective {
        if let Ok(stats) = repo::stats(&state.pool).await {
            page.torrent_total = view::format_count(stats.torrents);
            page.torrent_indexed = view::format_count(stats.indexed);
            page.torrent_bytes = view::format_bytes(stats.total_bytes);
            page.torrents_held = view::format_bytes(stats.bytes_held);
        }
        if page.status.dht_effective {
            if let Ok(summary) = dht::repo::summary(&state.pool).await {
                page.dht = Some(DhtAdminView {
                    nodes: view::format_count(summary.nodes),
                    stale_nodes: view::format_count(summary.stale_nodes),
                    discoveries: view::format_count(summary.discoveries),
                    pending: view::format_count(summary.pending),
                    fetched: view::format_count(summary.fetched),
                    failed: view::format_count(summary.failed),
                    blocked: view::format_count(summary.blocked),
                    skipped: view::format_count(summary.skipped),
                    observations: view::format_count(summary.observations),
                    blocklist: view::format_count(summary.blocklist),
                    queue_depth: view::format_count(summary.queue_depth),
                    last_run: summary
                        .last_run_at
                        .map(view::format_datetime)
                        .unwrap_or_else(|| "never".to_string()),
                });
            }
            if let Ok(runs) = dht::repo::recent_runs(&state.pool, 10).await {
                page.dht_runs = runs
                    .iter()
                    .map(|run| DhtRunView {
                        id: run.id.clone(),
                        started: view::format_datetime(run.started_at),
                        finished: run
                            .finished_at
                            .map(view::format_datetime)
                            .unwrap_or_else(|| "running".to_string()),
                        counters: run.counters_json.clone().unwrap_or_default(),
                        stopped: run.stopped_reason.clone().unwrap_or_default(),
                    })
                    .collect();
            }
            if let Ok(entries) = dht::repo::blocklist(&state.pool, 100).await {
                page.blocklist = entries
                    .iter()
                    .map(|entry| DhtBlockView {
                        hash: entry.sha1_hex.clone(),
                        reason: entry.reason.clone().unwrap_or_default(),
                        added: view::format_datetime(entry.added_at),
                        source: entry.source.clone().unwrap_or_default(),
                    })
                    .collect();
            }
        }
    }
    render(&page)
}

async fn setup_redirect() -> Response {
    Redirect::to("/torrents/setup").into_response()
}

async fn setup_post_redirect() -> Response {
    Redirect::permanent("/torrents/setup").into_response()
}

async fn accept_setup(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<AuthPrincipal>>,
    Form(form): Form<SetupForm>,
) -> Response {
    if !phrase_accepted(&form) {
        return (StatusCode::BAD_REQUEST, "You must type \"I understand\".\n").into_response();
    }
    let actor = audit_actor(principal);
    let status = match gate::status(&state.pool, &state.config).await {
        Ok(status) => status,
        Err(err) => return internal(err),
    };
    let want_torrents =
        form.accept.as_deref() == Some("yes") || form.accept_torrents.as_deref() == Some("yes");
    let want_dht = form.accept_dht.as_deref() == Some("yes");
    if !want_torrents && !want_dht {
        if status.acknowledged_at.is_some() && status.dht_acknowledged_at.is_some() {
            return Redirect::to("/torrents/setup").into_response();
        }
        return (
            StatusCode::BAD_REQUEST,
            "Tick at least one acknowledgement.\n",
        )
            .into_response();
    }
    if want_dht && status.acknowledged_at.is_none() && !want_torrents {
        return (
            StatusCode::BAD_REQUEST,
            "DHT cannot be acknowledged before the torrent legal warning is accepted.\n",
        )
            .into_response();
    }
    if want_torrents
        && status.acknowledged_at.is_none()
        && let Err(err) = gate::acknowledge_torrents(&state.pool, &actor).await
    {
        return (StatusCode::BAD_REQUEST, format!("{err}\n")).into_response();
    }
    if want_dht
        && status.dht_acknowledged_at.is_none()
        && let Err(err) = gate::acknowledge_dht(&state.pool, &actor).await
    {
        return (StatusCode::CONFLICT, format!("{err}\n")).into_response();
    }
    Redirect::to("/torrents/setup").into_response()
}

fn phrase_accepted(form: &SetupForm) -> bool {
    form.phrase.trim().eq_ignore_ascii_case("i understand")
}

fn disabled(
    headers: &HeaderMap,
    requested: Option<&str>,
    path: &str,
    show_admin: bool,
) -> Response {
    let page = TorrentsDisabledPage {
        theme: theme::resolve(headers, requested),
        nav: "torrents",
        active: "torrents",
        show_admin,
        path: path.to_string(),
    };
    // Honest 200: the route exists, it just explains that the feature is off.
    // The nav links here, so a 404 would be a lie about the route itself.
    render(page)
}

fn clean(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn row_view(record: &TorrentRecord) -> TorrentRowView {
    let (state_css, state_label) = state_style(&record.state);
    TorrentRowView {
        hash: record.info_hash.clone(),
        short: short(&record.info_hash),
        v2_short: record
            .info_hash_v2
            .as_deref()
            .map(short)
            .unwrap_or_default(),
        has_v2: record.info_hash_v2.is_some(),
        name: record.name.clone(),
        source_label: source_label(&record.source),
        size: view::format_bytes(record.total_bytes),
        file_count: view::format_count(record.file_count),
        availability_pct: pct(record.availability_pct),
        availability_label: format!(
            "{}%. {}",
            pct(record.availability_pct),
            view::format_bytes(record.bytes_held)
        ),
        state_css,
        state_label,
        kind_label: view::media_label(&record.kind),
    }
}

fn detail_view(
    detail: &localwayback_torrent::TorrentDetail,
    item_links: &[Option<String>],
) -> TorrentView {
    let record = &detail.torrent;
    let (state_css, state_label) = state_style(&record.state);
    let held = detail
        .files
        .iter()
        .filter(|file| file.state == "present")
        .count();
    let files = detail
        .files
        .iter()
        .zip(item_links.iter())
        .map(|(file, item_id)| {
            let (state_css, state_label) = file_state_style(&file.state);
            FileView {
                idx: file.idx,
                path: file.path.clone(),
                size: view::format_bytes(file.size_bytes),
                state_css,
                state_label,
                download_url: item_id.as_ref().map(|id| format!("/api/v1/items/{id}/raw")),
            }
        })
        .collect();
    TorrentView {
        hash: record.info_hash.clone(),
        short: short(&record.info_hash),
        v2: record.info_hash_v2.clone().unwrap_or_default(),
        has_v2: record.info_hash_v2.is_some(),
        name: record.name.clone(),
        source_label: source_label(&record.source),
        source_ref: record.source_ref.clone().unwrap_or_default(),
        state_css,
        state_label,
        kind_label: view::media_label(&record.kind),
        size: view::format_bytes(record.total_bytes),
        file_count: view::format_count(record.file_count),
        piece_length: record
            .piece_length
            .map(view::format_bytes)
            .unwrap_or_else(|| "unknown".to_string()),
        private: *record.private,
        is_hybrid: *record.is_hybrid,
        created_by: record
            .created_by
            .clone()
            .unwrap_or_else(|| "unknown".to_string()),
        creation_date: record
            .creation_date
            .map(view::format_datetime)
            .unwrap_or_else(|| "unknown".to_string()),
        comment: record.comment.clone().unwrap_or_default(),
        first_seen: view::format_datetime(record.first_seen_at),
        last_seen: view::format_datetime(record.last_seen_at),
        indexed: record
            .indexed_at
            .map(view::format_datetime)
            .unwrap_or_else(|| "not indexed".to_string()),
        magnet: record.magnet.clone().unwrap_or_default(),
        has_torrent: record.torrent_blob_hash.is_some(),
        torrent_url: format!("/torrents/{}/torrent", record.info_hash),
        policy: record.download_policy.clone(),
        policies: DownloadPolicy::ALL
            .iter()
            .map(|policy| PolicyOption {
                value: policy.as_str().to_string(),
                label: policy_label(policy.as_str()),
                selected: record.download_policy == policy.as_str(),
            })
            .collect(),
        availability_pct: pct(record.availability_pct),
        availability_label: format!(
            "{}% held ({} of {})",
            pct(record.availability_pct),
            view::format_bytes(record.bytes_held),
            view::format_bytes(record.total_bytes)
        ),
        bytes_held: view::format_bytes(record.bytes_held),
        held_files: format!(
            "{} of {} file(s) present",
            view::format_count(held as i64),
            view::format_count(record.file_count)
        ),
        nothing_held: held == 0 && record.bytes_held == 0,
        files,
        trackers: detail
            .trackers
            .iter()
            .map(|tracker| TrackerView {
                url: tracker.url.clone(),
                tier: tracker.tier,
                kind: tracker.kind.clone(),
            })
            .collect(),
        webseeds: detail
            .webseeds
            .iter()
            .map(|webseed| webseed.url.clone())
            .collect(),
        sources: detail
            .sources
            .iter()
            .map(|source| SourceView {
                kind: source.kind.clone(),
                value: source.value.clone(),
                policy: source.policy.clone(),
            })
            .collect(),
    }
}

fn facet_groups(facets: &TorrentFacets) -> FacetGroups {
    FacetGroups {
        sources: facets
            .sources
            .iter()
            .map(|(key, count)| Facet {
                key: key.clone(),
                label: source_label(key),
                count_label: view::format_count(*count),
            })
            .collect(),
        states: facets
            .states
            .iter()
            .map(|(key, count)| Facet {
                key: key.clone(),
                label: key.clone(),
                count_label: view::format_count(*count),
            })
            .collect(),
        kinds: facets
            .kinds
            .iter()
            .map(|(key, count)| Facet {
                key: key.clone(),
                label: view::media_label(key),
                count_label: view::format_count(*count),
            })
            .collect(),
    }
}

fn source_label(source: &str) -> String {
    match source {
        "ia_torrent" => "IA · torrent",
        "upload" => "upload",
        "magnet" => "magnet",
        "url" => "url",
        "dht" => "DHT",
        other => other,
    }
    .to_string()
}

fn state_style(state: &str) -> (String, String) {
    match state {
        "indexed" | "complete" => ("ok".to_string(), state.to_string()),
        "partial" => ("warn".to_string(), "partial".to_string()),
        "discovered" | "metadata" => ("warn".to_string(), state.to_string()),
        "blocked" | "failed" => ("bad".to_string(), state.to_string()),
        other => ("none".to_string(), other.to_string()),
    }
}

fn file_state_style(state: &str) -> (String, String) {
    match state {
        "present" => ("ok".to_string(), "present".to_string()),
        "fetching" => ("warn".to_string(), "fetching".to_string()),
        "missing" => ("none".to_string(), "not archived".to_string()),
        "skipped" => ("none".to_string(), "skipped".to_string()),
        "blocked" => ("bad".to_string(), "blocked".to_string()),
        other => ("none".to_string(), other.to_string()),
    }
}

fn policy_label(policy: &str) -> String {
    match policy {
        "metadata" => "Metadata only".to_string(),
        "files" => "Selected files".to_string(),
        "all" => "Everything".to_string(),
        other => other.to_string(),
    }
}

fn pct(value: f64) -> u32 {
    if !value.is_finite() {
        return 0;
    }
    (value * 100.0).round().clamp(0.0, 100.0) as u32
}

fn short(hash: &str) -> String {
    if hash.len() <= 16 {
        return hash.to_string();
    }
    format!("{}…{}", &hash[..8], &hash[hash.len() - 8..])
}

fn internal(err: impl std::fmt::Display) -> Response {
    tracing::error!(error = %err, "torrent reader query failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "the archive could not answer this request\n",
    )
        .into_response()
}
