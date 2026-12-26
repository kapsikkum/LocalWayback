//! Reader routes backed by the real repositories.

use std::sync::Arc;
use std::time::Instant;

use askama::Template;
use axum::Router;
use axum::extract::{Extension, Form, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use localwayback_app::AppState;
use localwayback_auth::{
    AuthPrincipal, Caller, ItemEditError, RequiredAccess, Viewer, may_edit_item,
};
use localwayback_core::Access;
use localwayback_core::domain::Visibility;
use localwayback_core::repos::{blobs, collections, items, replicas, saved_searches, tags};
use localwayback_core::search::{self, SearchFilter};
use localwayback_core::validation::{
    validate_collection_name, validate_description, validate_tag_count, validate_title,
};
use localwayback_export::{ExportFormat, ExportScope, ExportService};
use localwayback_preview::{Kind, PreviewError};
use serde::Deserialize;

use crate::view::{self, ItemView};
use crate::web::theme;

#[derive(Deserialize)]
pub struct ThemeQuery {
    theme: Option<String>,
}

#[derive(Deserialize)]
pub struct SearchQuery {
    q: Option<String>,
    offset: Option<i64>,
    limit: Option<i64>,
    origin: Option<String>,
    media_kind: Option<String>,
    tag: Option<String>,
    collection: Option<String>,
    theme: Option<String>,
    saved: Option<String>,
    /// Raw feed token, used only to emit autodiscovery links.
    feed: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct SearchParams {
    q: String,
    origin: Option<String>,
    media_kind: Option<String>,
    tag: Option<String>,
    collection: Option<String>,
    saved: Option<String>,
}

fn percent_encode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

impl SearchParams {
    fn without_saved(&self) -> Self {
        Self {
            saved: None,
            ..self.clone()
        }
    }

    fn clear_filters(&self) -> Self {
        Self {
            q: self.q.clone(),
            ..Self::default()
        }
    }

    fn href(&self) -> String {
        let mut out = format!("/search?q={}", percent_encode(&self.q));
        if let Some(origin) = self.origin.as_deref().filter(|value| !value.is_empty()) {
            out.push_str(&format!("&origin={}", percent_encode(origin)));
        }
        if let Some(kind) = self.media_kind.as_deref().filter(|value| !value.is_empty()) {
            out.push_str(&format!("&media_kind={}", percent_encode(kind)));
        }
        if let Some(tag) = self.tag.as_deref().filter(|value| !value.is_empty()) {
            out.push_str(&format!("&tag={}", percent_encode(tag)));
        }
        if let Some(collection) = self.collection.as_deref().filter(|value| !value.is_empty()) {
            out.push_str(&format!("&collection={}", percent_encode(collection)));
        }
        if let Some(saved) = self.saved.as_deref().filter(|value| !value.is_empty()) {
            out.push_str(&format!("&saved={}", percent_encode(saved)));
        }
        out
    }

    fn page_href(&self, offset: i64, limit: i64) -> String {
        format!("{}&offset={offset}&limit={limit}", self.href())
    }

    fn toggle_origin(&self, key: &str) -> String {
        let mut next = self.without_saved();
        next.origin = (self.origin.as_deref() != Some(key)).then(|| key.to_string());
        next.href()
    }

    fn toggle_kind(&self, key: &str) -> String {
        let mut next = self.without_saved();
        next.media_kind = (self.media_kind.as_deref() != Some(key)).then(|| key.to_string());
        next.href()
    }

    fn toggle_tag(&self, key: &str) -> String {
        let mut next = self.without_saved();
        next.tag = (self.tag.as_deref() != Some(key)).then(|| key.to_string());
        next.href()
    }

    fn toggle_collection(&self, key: &str) -> String {
        let mut next = self.without_saved();
        next.collection = (self.collection.as_deref() != Some(key)).then(|| key.to_string());
        next.href()
    }

    fn remove_origin(&self) -> String {
        let mut next = self.without_saved();
        next.origin = None;
        next.href()
    }

    fn remove_kind(&self) -> String {
        let mut next = self.without_saved();
        next.media_kind = None;
        next.href()
    }

    fn remove_tag(&self) -> String {
        let mut next = self.without_saved();
        next.tag = None;
        next.href()
    }

    fn remove_collection(&self) -> String {
        let mut next = self.without_saved();
        next.collection = None;
        next.href()
    }
}

#[derive(Template)]
#[template(path = "reader/index.html")]
struct IndexPage {
    theme: &'static str,
    nav: &'static str,
    is_admin: bool,
    stats: view::Stats,
    recent: Vec<ItemView>,
    recent_captures: Vec<view::CaptureCardView>,
    collections: Vec<view::CollectionView>,
    origins: Vec<view::OriginView>,
    tiers: Vec<view::TierView>,
    tags: Vec<view::TagView>,
}

#[derive(Template)]
#[template(path = "reader/search.html")]
struct SearchPage {
    theme: &'static str,
    nav: &'static str,
    search: view::SearchView,
}

#[derive(Template)]
#[template(path = "reader/saved_feed.html")]
struct SavedFeedPage {
    theme: &'static str,
    nav: &'static str,
    id: String,
    name: String,
    rss_url: String,
    atom_url: String,
    search_href: String,
}

#[derive(Template)]
#[template(path = "reader/item.html")]
struct ItemPage {
    theme: &'static str,
    nav: &'static str,
    detail: view::ItemDetail,
}

#[derive(Template)]
#[template(path = "reader/collections.html")]
struct CollectionsPage {
    theme: &'static str,
    nav: &'static str,
    tree: Vec<view::CollectionView>,
    collections: Vec<view::CollectionView>,
    recent: Vec<ItemView>,
    total: String,
    can_write: bool,
    can_curate: bool,
}

#[derive(Template)]
#[template(path = "reader/collection.html")]
struct CollectionPage {
    theme: &'static str,
    nav: &'static str,
    detail: view::CollectionDetail,
}

#[derive(Template)]
#[template(path = "reader/tag.html")]
struct TagPage {
    theme: &'static str,
    nav: &'static str,
    tag: view::TagView,
    items: Vec<ItemView>,
    related: Vec<view::TagView>,
}

#[derive(Template)]
#[template(path = "reader/not_found.html")]
struct NotFoundPage {
    theme: &'static str,
    nav: &'static str,
    path: String,
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/", get(index))
        .route("/search", get(search))
        .route("/search/saved", post(create_saved_search))
        .route("/search/saved/{id}/delete", post(delete_saved_search))
        .route("/search/saved/{id}/feed", post(create_saved_feed))
        .route("/search/saved/{id}/feed/revoke", post(revoke_saved_feed))
        .route("/items/{id}", get(item))
        .route("/items/{id}/edit", post(edit_item))
        .route("/items/{id}/delete", post(delete_item))
        .route("/items/{id}/pin", post(pin_item))
        .route("/items/{id}/unpin", post(unpin_item))
        .route(
            "/collections",
            get(collections_page).post(create_collection),
        )
        .route("/collections/{slug}", get(collection_page))
        .route("/collections/{slug}/edit", post(edit_collection))
        .route(
            "/collections/{slug}/visibility",
            post(set_collection_visibility),
        )
        .route("/collections/{slug}/delete", post(delete_collection))
        .route("/tags/{tag}", get(tag_page))
        .route("/export", get(export_page).post(create_export))
}

pub fn render<T: Template>(template: T) -> Response {
    match template.render() {
        Ok(body) => Html(body).into_response(),
        Err(err) => {
            tracing::error!(error = %err, "template rendering failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "template rendering failed\n",
            )
                .into_response()
        }
    }
}

pub fn not_found(headers: &HeaderMap, requested: Option<&str>, path: String) -> Response {
    let page = NotFoundPage {
        theme: theme::resolve(headers, requested),
        nav: "",
        path,
    };
    let mut response = render(page);
    *response.status_mut() = StatusCode::NOT_FOUND;
    response
}

fn internal(err: impl std::fmt::Display) -> Response {
    tracing::error!(error = %err, "reader query failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "the archive could not answer this request\n",
    )
        .into_response()
}

pub(crate) fn can_write(principal: &AuthPrincipal) -> bool {
    principal.is_admin() || principal.allows(RequiredAccess::Write)
}

fn can_curate(principal: &AuthPrincipal) -> bool {
    principal.is_admin() || principal.allows(RequiredAccess::Curate)
}

fn forbidden(headers: &HeaderMap) -> Response {
    crate::auth::render_error(
        headers,
        StatusCode::FORBIDDEN,
        "Forbidden",
        "Your role or token scope does not allow this action.",
    )
}

fn rejected(headers: &HeaderMap, detail: impl Into<String>) -> Response {
    crate::auth::render_error(
        headers,
        StatusCode::UNPROCESSABLE_ENTITY,
        "Invalid request",
        detail,
    )
}

fn core_error_response(headers: &HeaderMap, err: localwayback_core::CoreError) -> Response {
    let (status, title, detail) = match err {
        localwayback_core::CoreError::Conflict(message) => {
            (StatusCode::CONFLICT, "Conflict", message)
        }
        localwayback_core::CoreError::InvalidInput(message) => {
            (StatusCode::UNPROCESSABLE_ENTITY, "Invalid request", message)
        }
        localwayback_core::CoreError::NotFound(message) => {
            (StatusCode::NOT_FOUND, "Not found", message)
        }
        other => {
            tracing::error!(error = %other, "reader mutation failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Server error",
                "The archive could not complete this request.".to_string(),
            )
        }
    };
    crate::auth::render_error(headers, status, title, detail)
}

async fn require_item_editor_ui(
    state: &AppState,
    headers: &HeaderMap,
    principal: &AuthPrincipal,
    id: &str,
) -> Result<(), Response> {
    localwayback_auth::require_item_editor(&state.pool, principal, id)
        .await
        .map_err(|err| match err {
            ItemEditError::Forbidden => forbidden(headers),
            ItemEditError::Core(err) => core_error_response(headers, err),
        })
}

async fn load_visible_item(
    state: &AppState,
    headers: &HeaderMap,
    access: Access,
    id: &str,
) -> Result<items::ItemRecord, Response> {
    let record = match items::get(&state.pool, id).await {
        Ok(Some(record)) => record,
        Ok(None) => return Err(not_found(headers, None, format!("/items/{id}"))),
        Err(err) => return Err(core_error_response(headers, err)),
    };
    if record.deleted_at.is_some() || !access.can_read_state(&record) {
        return Err(not_found(headers, None, format!("/items/{id}")));
    }
    Ok(record)
}

async fn index(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    principal: Option<Extension<AuthPrincipal>>,
    headers: HeaderMap,
    Query(query): Query<ThemeQuery>,
) -> Response {
    let result: Result<_, localwayback_core::CoreError> = async {
        let item_count = items::count_visible(&state.pool, access).await?;
        let capture_count = localwayback_ia::repo::count(&state.pool).await.unwrap_or(0);
        let repo_count = localwayback_git::store::list_repos(&state.pool)
            .await
            .map(|repos| repos.len() as i64)
            .unwrap_or(0);
        let mut recent = items::list(&state.pool, &Default::default(), None, 64, access).await?;
        // Crawl runs and manifests are real archived blobs, but they are
        // plumbing; the user-facing crawl surface is /web. Keep the home
        // "Recently added" strip for uploaded and imported content.
        recent.items.retain(|item| item.origin != "crawl");
        recent.items.truncate(8);
        let recent_captures = localwayback_ia::repo::list_recent_pages(&state.pool, 8)
            .await
            .unwrap_or_default();
        let all_collections = collections::list_with_counts(&state.pool, access).await?;
        let origins = items::count_by_origin_visible(&state.pool, access).await?;
        let mut tag_counts = tags::list_with_counts(&state.pool, None, 12, access).await?;
        tag_counts.retain(|tag| tag.count > 0);
        let mut tiers = Vec::new();
        for tier in &state.config.storage.tiers {
            let count = replicas::tier_present_count(&state.pool, &tier.name).await?;
            tiers.push(view::TierView {
                name: tier.name.clone(),
                role: tier.role.clone(),
                count,
                count_label: view::format_count(count),
                writable: tier.writable,
            });
        }
        let bytes = blobs::total_bytes(&state.pool).await?;
        Ok((
            item_count,
            capture_count,
            repo_count,
            recent,
            recent_captures,
            all_collections,
            origins,
            tag_counts,
            tiers,
            bytes,
        ))
    }
    .await;

    let (
        item_count,
        capture_count,
        repo_count,
        recent,
        recent_captures,
        all_collections,
        origins,
        tag_counts,
        tiers,
        bytes,
    ) = match result {
        Ok(values) => values,
        Err(err) => return internal(err),
    };

    let mut collections: Vec<view::CollectionView> = all_collections
        .iter()
        .map(view::CollectionView::from_summary)
        .collect();
    for (collection, summary) in collections.iter_mut().zip(all_collections.iter()) {
        collection.depth = view::collection_depth(summary, &all_collections);
    }
    collections.sort_by(|left, right| {
        right
            .count
            .cmp(&left.count)
            .then_with(|| left.name.cmp(&right.name))
    });
    collections.truncate(6);

    let is_admin = principal
        .map(|Extension(principal)| principal.is_admin())
        .unwrap_or(!state.auth_enabled);
    render(IndexPage {
        theme: theme::resolve(&headers, query.theme.as_deref()),
        nav: "browse",
        is_admin,
        stats: view::Stats {
            items: view::format_count(item_count),
            captures: view::format_count(capture_count),
            repos: view::format_count(repo_count),
            tiers: state.tier_count().to_string(),
            bytes: view::format_bytes(bytes),
        },
        recent: item_views(&state, &recent.items).await,
        recent_captures: recent_captures
            .iter()
            .map(view::CaptureCardView::from_record)
            .collect(),
        collections,
        origins: origins
            .iter()
            .map(|stat| view::OriginView::from_stat(stat, item_count))
            .collect(),
        tiers,
        tags: tag_counts.iter().map(view::TagView::from_count).collect(),
    })
}

fn highlight_terms(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .take(16)
        .map(|term| {
            term.trim_matches(|c: char| !c.is_alphanumeric())
                .to_string()
        })
        .filter(|term| !term.is_empty())
        .collect()
}

fn saved_search_access(
    auth_disabled: bool,
    principal: Option<&AuthPrincipal>,
    record: &saved_searches::SavedSearchRecord,
) -> bool {
    if auth_disabled {
        return true;
    }
    principal.is_some_and(|principal| {
        principal.authenticated
            && (principal.is_admin()
                || (principal.user_id.is_some()
                    && principal.user_id.as_deref() == record.user_id.as_deref()))
    })
}

fn filter_summary(filters: &saved_searches::SavedSearchFilters) -> String {
    let mut parts = Vec::new();
    if let Some(origin) = &filters.origin {
        parts.push(format!("origin: {origin}"));
    }
    if let Some(kind) = &filters.media_kind {
        parts.push(format!("kind: {kind}"));
    }
    if let Some(collection) = &filters.collection {
        parts.push(format!("collection: {collection}"));
    }
    if let Some(tag) = &filters.tag {
        parts.push(format!("tag: {tag}"));
    }
    if parts.is_empty() {
        "no filters".to_string()
    } else {
        parts.join(" · ")
    }
}

async fn search(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    headers: HeaderMap,
    principal: Option<Extension<AuthPrincipal>>,
    Query(query): Query<SearchQuery>,
) -> Response {
    let principal = principal.map(|Extension(principal)| principal);
    let auth_disabled = !state.auth.enabled();
    let signed_in = auth_disabled || principal.as_ref().is_some_and(|p| p.authenticated);

    let mut saved_record = None;
    if let Some(id) = query.saved.as_deref().filter(|value| !value.is_empty()) {
        match saved_searches::get(&state.pool, id).await {
            Ok(Some(record)) if saved_search_access(auth_disabled, principal.as_ref(), &record) => {
                saved_record = Some(record);
            }
            Ok(_) => {}
            Err(err) => return internal(err),
        }
    }

    let mut filter = SearchFilter::default();
    let mut sort = search::SearchSort::Relevance;
    let mut saved_id = None;
    let mut saved_name = None;
    let mut saved_filters = None;
    let mut resolved_collection = None;

    if let Some(record) = &saved_record {
        match saved_searches::resolve(&state.pool, record).await {
            Ok(resolved) => {
                filter = resolved.filter;
                sort = resolved.sort;
                saved_filters = Some(resolved.filters);
            }
            Err(localwayback_core::CoreError::NotFound(_)) => {}
            Err(err) => return internal(err),
        }
        let _ = saved_searches::touch_run(&state.pool, &record.id).await;
        saved_id = Some(record.id.clone());
        saved_name = Some(record.name.clone());
    } else {
        filter = SearchFilter {
            origin: query.origin.clone().filter(|value| !value.is_empty()),
            media_kind: query.media_kind.clone().filter(|value| !value.is_empty()),
            ..Default::default()
        };
        if let Some(tag) = query.tag.as_deref().filter(|value| !value.is_empty()) {
            let (namespace, value) = tags::split_tag(tag);
            filter.tag = Some((namespace.to_string(), value.to_string()));
        }
        if let Some(collection) = query
            .collection
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            let found = match collections::get_by_slug(&state.pool, collection).await {
                Ok(Some(found)) => Some(found),
                Ok(None) => match collections::get(&state.pool, collection).await {
                    Ok(found) => found,
                    Err(err) => return internal(err),
                },
                Err(err) => return internal(err),
            };
            if let Some(found) = found {
                resolved_collection = Some(found.slug.clone());
                filter.collection_id = Some(found.id);
            }
        }
    }

    let active_collection = saved_filters
        .as_ref()
        .and_then(|filters| filters.collection.clone())
        .or(resolved_collection);
    let active_tag = filter.tag.as_ref().map(|(namespace, value)| {
        if namespace.is_empty() {
            value.clone()
        } else {
            format!("{namespace}:{value}")
        }
    });

    let raw_query = saved_record
        .as_ref()
        .map(|record| record.query.clone())
        .or(query.q)
        .unwrap_or_default();
    let trimmed = raw_query.trim();
    let limit = query.limit.unwrap_or(20).clamp(1, 100);
    let offset = query.offset.unwrap_or(0).max(0);

    let params = SearchParams {
        q: trimmed.to_string(),
        origin: filter.origin.clone(),
        media_kind: filter.media_kind.clone(),
        tag: active_tag.clone(),
        collection: active_collection.clone(),
        saved: saved_id.clone(),
    };
    let mut search_view = view::SearchView {
        query: trimmed.to_string(),
        limit,
        offset,
        page: offset / limit + 1,
        signed_in,
        can_save: signed_in && !trimmed.is_empty(),
        saved_id,
        saved_name,
        active_tag: active_tag.clone(),
        active_collection: active_collection.clone(),
        clear_href: params.clear_filters().href(),
        remove_origin_href: params.remove_origin(),
        remove_kind_href: params.remove_kind(),
        remove_tag_href: params.remove_tag(),
        remove_collection_href: params.remove_collection(),
        previous_href: params.page_href((offset - limit).max(0), limit),
        next_href: params.page_href(offset + limit, limit),
        ..Default::default()
    };

    if !trimmed.is_empty() {
        let started = Instant::now();
        let page = match search::search_with_sort(
            &state.pool,
            trimmed,
            &filter,
            sort,
            limit,
            offset,
            access,
        )
        .await
        {
            Ok(page) => page,
            Err(localwayback_core::CoreError::InvalidInput(_)) => search::SearchPage {
                items: Vec::new(),
                total: 0,
            },
            Err(err) => return internal(err),
        };
        let facets = match search::facets(&state.pool, trimmed, access).await {
            Ok(facets) => facets,
            Err(localwayback_core::CoreError::InvalidInput(_)) => Default::default(),
            Err(err) => return internal(err),
        };
        let elapsed = started.elapsed().as_secs_f64();
        let terms = highlight_terms(trimmed);

        search_view.total = page.total;
        search_view.total_label = view::format_count(page.total);
        search_view.elapsed = format!("{elapsed:.3}");
        search_view.pages = if page.total > 0 {
            (page.total + limit - 1) / limit
        } else {
            0
        };
        search_view.previous_offset = (offset - limit).max(0);
        search_view.next_offset = offset + limit;
        search_view.active_origin = filter.origin.clone();
        search_view.active_kind = filter.media_kind.clone();
        let mut item_views = item_views(&state, &page.items).await.into_iter();
        search_view.hits = page
            .items
            .iter()
            .map(|item| {
                let title = view::highlight(&item.title, &terms);
                let snippet = view::highlight(
                    item.description
                        .as_deref()
                        .or(item.original_filename.as_deref())
                        .unwrap_or(""),
                    &terms,
                );
                view::SearchHit {
                    item: item_views
                        .next()
                        .unwrap_or_else(|| ItemView::from_record(item)),
                    title,
                    snippet,
                }
            })
            .collect();
        search_view.origins = facets
            .origins
            .iter()
            .map(|facet| view::FacetView {
                key: facet.key.clone(),
                label: view::origin_label(&facet.key),
                count: facet.count,
                count_label: view::format_count(facet.count),
                css: view::origin_css(&facet.key),
                active: filter.origin.as_deref() == Some(facet.key.as_str()),
                href: params.toggle_origin(&facet.key),
            })
            .collect();
        search_view.media_kinds = facets
            .media_kinds
            .iter()
            .map(|facet| view::FacetView {
                key: facet.key.clone(),
                label: view::media_label(&facet.key),
                count: facet.count,
                count_label: view::format_count(facet.count),
                css: String::new(),
                active: filter.media_kind.as_deref() == Some(facet.key.as_str()),
                href: params.toggle_kind(&facet.key),
            })
            .collect();
        search_view.tags = facets
            .tags
            .iter()
            .map(|facet| view::FacetView {
                // The facet query already returns `namespace:value` as the key.
                key: facet.key.clone(),
                label: facet.key.clone(),
                count: facet.count,
                count_label: view::format_count(facet.count),
                css: String::new(),
                active: active_tag.as_deref() == Some(facet.key.as_str()),
                href: params.toggle_tag(&facet.key),
            })
            .collect();
        search_view.collections = facets
            .collections
            .iter()
            .map(|facet| view::FacetView {
                key: facet.key.clone(),
                label: facet.label.clone().unwrap_or_else(|| facet.key.clone()),
                count: facet.count,
                count_label: view::format_count(facet.count),
                css: String::new(),
                active: active_collection.as_deref() == Some(facet.key.as_str()),
                href: params.toggle_collection(&facet.key),
            })
            .collect();
    }

    if signed_in {
        let owner = if auth_disabled {
            None
        } else {
            principal.as_ref().and_then(|p| p.user_id.clone())
        };
        match saved_searches::list(&state.pool, owner.as_deref(), auth_disabled).await {
            Ok(rows) => {
                search_view.saved = rows
                    .iter()
                    .map(|row| {
                        let filters: saved_searches::SavedSearchFilters =
                            serde_json::from_str(&row.filters_json).unwrap_or_default();
                        view::SavedSearchView {
                            id: row.id.clone(),
                            name: row.name.clone(),
                            query: row.query.clone(),
                            filter_summary: filter_summary(&filters),
                            run_href: format!("/search?saved={}", row.id),
                            has_feed: *row.has_feed_token,
                        }
                    })
                    .collect();
            }
            Err(err) => return internal(err),
        }
    }

    if let Some(token) = query.feed.as_deref().filter(|value| {
        !value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    }) {
        match saved_searches::resolve_feed_token(&state.pool, token).await {
            Ok(Some(record)) if saved_search_access(auth_disabled, principal.as_ref(), &record) => {
                let base = state.config.server.base_url.trim_end_matches('/');
                search_view.feed_rss = Some(format!("{base}/feeds/search/{token}.xml"));
                search_view.feed_atom = Some(format!("{base}/feeds/search/{token}.atom"));
            }
            Ok(_) => {}
            Err(err) => return internal(err),
        }
    }

    render(SearchPage {
        theme: theme::resolve(&headers, query.theme.as_deref()),
        nav: "browse",
        search: search_view,
    })
}

#[derive(Deserialize)]
struct SavedSearchForm {
    name: String,
    q: String,
    origin: Option<String>,
    media_kind: Option<String>,
    tag: Option<String>,
    collection: Option<String>,
}

async fn create_saved_search(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<AuthPrincipal>>,
    Form(form): Form<SavedSearchForm>,
) -> Response {
    let principal = principal.map(|Extension(principal)| principal);
    let auth_disabled = !state.auth.enabled();
    let owner = if auth_disabled {
        None
    } else {
        match principal.as_ref().and_then(|p| p.user_id.clone()) {
            Some(owner) if principal.as_ref().is_some_and(|p| p.authenticated) => Some(owner),
            _ => return Redirect::to("/login?next=/search").into_response(),
        }
    };
    let new = saved_searches::NewSavedSearch {
        name: form.name,
        query: form.q,
        filters: saved_searches::SavedSearchFilters {
            origin: form.origin.filter(|value| !value.is_empty()),
            media_kind: form.media_kind.filter(|value| !value.is_empty()),
            tag: form.tag.filter(|value| !value.is_empty()),
            collection: form.collection.filter(|value| !value.is_empty()),
        },
        sort: "relevance".to_string(),
    };
    match saved_searches::create(&state.pool, owner.as_deref(), &new).await {
        Ok(record) => Redirect::to(&format!("/search?saved={}", record.id)).into_response(),
        Err(localwayback_core::CoreError::InvalidInput(message)) => crate::auth::render_error(
            &HeaderMap::new(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "Saved search rejected",
            message,
        ),
        Err(err) => internal(err),
    }
}

async fn delete_saved_search(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<AuthPrincipal>>,
    Path(id): Path<String>,
) -> Response {
    let principal = principal.map(|Extension(principal)| principal);
    let auth_disabled = !state.auth.enabled();
    let record = match saved_searches::get(&state.pool, &id).await {
        Ok(Some(record)) if saved_search_access(auth_disabled, principal.as_ref(), &record) => {
            record
        }
        Ok(_) => return Redirect::to("/search").into_response(),
        Err(err) => return internal(err),
    };
    if let Err(err) = saved_searches::delete(&state.pool, &record.id).await {
        return internal(err);
    }
    Redirect::to("/search").into_response()
}

async fn create_saved_feed(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    principal: Option<Extension<AuthPrincipal>>,
    Path(id): Path<String>,
) -> Response {
    let principal = principal.map(|Extension(principal)| principal);
    let auth_disabled = !state.auth.enabled();
    let record = match saved_searches::get(&state.pool, &id).await {
        Ok(Some(record)) if saved_search_access(auth_disabled, principal.as_ref(), &record) => {
            record
        }
        Ok(_) => return Redirect::to("/search").into_response(),
        Err(err) => return internal(err),
    };
    let token = match saved_searches::mint_feed_token(&state.pool, &record.id).await {
        Ok(token) => token,
        Err(err) => return internal(err),
    };
    let base = state.config.server.base_url.trim_end_matches('/');
    let mut response = render(SavedFeedPage {
        theme: theme::resolve(&headers, None),
        nav: "browse",
        id: record.id.clone(),
        name: record.name,
        rss_url: format!("{base}/feeds/search/{token}.xml"),
        atom_url: format!("{base}/feeds/search/{token}.atom"),
        search_href: format!("/search?saved={}", record.id),
    });
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

async fn revoke_saved_feed(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<AuthPrincipal>>,
    Path(id): Path<String>,
) -> Response {
    let principal = principal.map(|Extension(principal)| principal);
    let auth_disabled = !state.auth.enabled();
    let record = match saved_searches::get(&state.pool, &id).await {
        Ok(Some(record)) if saved_search_access(auth_disabled, principal.as_ref(), &record) => {
            record
        }
        Ok(_) => return Redirect::to("/search").into_response(),
        Err(err) => return internal(err),
    };
    if let Err(err) = saved_searches::revoke_feed_token(&state.pool, &record.id).await {
        return internal(err);
    }
    Redirect::to(&format!("/search?saved={}", record.id)).into_response()
}

async fn item(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Caller(principal): Caller,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<ThemeQuery>,
) -> Response {
    let can_curate = can_curate(&principal);
    let can_write = can_write(&principal);
    let result: Result<_, localwayback_core::CoreError> = async {
        let Some(record) = items::get(&state.pool, &id).await? else {
            return Ok(None);
        };
        // Private and embargoed items, including their takedown tombstones,
        // are indistinguishable from a missing item for this caller.
        if !access.can_read_state(&record) {
            return Ok(None);
        }
        if record.deleted_at.is_some() && record.takedown_notice.is_none() {
            // An ordinary soft delete stays a 404. Only a takedown leaves a
            // public tombstone with a notice.
            return Ok(None);
        }
        let deleted = record.deleted_at.is_some();
        let item_tags = tags::for_item(&state.pool, &id).await?;
        let item_collections = collections::for_item(&state.pool, &id).await?;
        let owner = if !deleted && can_write && !can_curate {
            items::created_by(&state.pool, &id).await?
        } else {
            None
        };
        let checks = items::origin_checks(&state.pool, &id).await?;
        let blob_hash = record.primary_blob_hash.clone();
        let mut related = Vec::new();
        let mut replica_rows = Vec::new();
        let mut sha256 = None;
        if !deleted {
            if let Some(hash) = &blob_hash
                && let Some(blob) = blobs::get(&state.pool, hash).await?
            {
                sha256 = Some(blob.sha256_hex);
            }
            related = items::find_related_visible(
                &state.pool,
                &record.id,
                &record.title,
                record.size_bytes,
                blob_hash.as_deref(),
                sha256.as_deref(),
                access,
            )
            .await?;
            if let Some(hash) = &blob_hash {
                replica_rows = replicas::list_for_blob(&state.pool, hash).await?;
            }
        }
        related.retain(|candidate| candidate.id != id);
        Ok(Some((
            record,
            item_tags,
            item_collections,
            owner,
            checks,
            related,
            replica_rows,
            sha256,
        )))
    }
    .await;

    let (record, item_tags, item_collections, owner, checks, related, replica_rows, sha256) =
        match result {
            Ok(Some(values)) => values,
            Ok(None) => return not_found(&headers, query.theme.as_deref(), format!("/items/{id}")),
            Err(err) => return internal(err),
        };

    let deleted = record.deleted_at.is_some();
    let can_edit = !deleted && may_edit_item(&principal, owner.as_deref());
    let tag_names = item_tags
        .iter()
        .map(|tag| view::tag_name(&tag.namespace, &tag.value))
        .collect::<Vec<_>>();
    let tags_input = tag_names.join("\n");
    let tags_original = serde_json::to_string(&tag_names).unwrap_or_else(|_| "[]".to_string());
    let collection_value = match item_collections.len() {
        0 => String::new(),
        1 => item_collections[0].slug.clone(),
        _ => "__keep__".to_string(),
    };
    let mut collection_options: Vec<view::CollectionLink> = Vec::new();
    if can_edit {
        // Public callers only see public/unlisted collections, but an item's
        // own private collections still appear because they are its current
        // membership.
        let all_collections = match collections::list_visible(&state.pool, access).await {
            Ok(rows) => rows,
            Err(err) => return internal(err),
        };
        for collection in all_collections.iter().chain(item_collections.iter()) {
            if !collection_options
                .iter()
                .any(|link| link.slug == collection.slug)
            {
                collection_options.push(view::collection_link(collection));
            }
        }
    }
    let detail = view::ItemDetail {
        item: ItemView::from_record(&record),
        provenance_json: record.provenance_json.clone(),
        visibility: record.visibility.clone(),
        tags: item_tags.iter().map(view::TagView::from_record).collect(),
        collections: item_collections.iter().map(view::collection_link).collect(),
        replicas: replica_rows.iter().map(view::replica_view).collect(),
        related: related.iter().map(ItemView::from_record).collect(),
        preview: if deleted {
            view::PreviewView::none()
        } else {
            load_preview(&state, record.primary_blob_hash.as_deref(), &record).await
        },
        origin_checks: checks
            .iter()
            .map(|check| view::OriginCheckView {
                algorithm: check.algorithm.clone(),
                expected: check.expected.clone().unwrap_or_else(|| "none".to_string()),
                actual: check.actual.clone().unwrap_or_else(|| "none".to_string()),
                verdict: check.verdict.clone(),
                verdict_css: if check.verdict == "verified" {
                    "ok".to_string()
                } else if check.verdict == "mismatch" {
                    "bad".to_string()
                } else {
                    "none s-dash".to_string()
                },
            })
            .collect(),
        blake3: record.primary_blob_hash.clone(),
        sha256,
        deleted,
        takedown_notice: record.takedown_notice.clone(),
        takedown_at: record.deleted_at.map(view::format_datetime),
        can_edit,
        can_curate,
        tags_input,
        tags_original,
        collection_value,
        collection_options,
    };

    render(ItemPage {
        theme: theme::resolve(&headers, query.theme.as_deref()),
        nav: "browse",
        detail,
    })
}

#[derive(Deserialize)]
struct EditItemForm {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    tags: Option<String>,
    #[serde(default)]
    original_tags: Option<String>,
    #[serde(default)]
    collection: Option<String>,
}

fn parse_tag_list(raw: &str) -> Vec<String> {
    let mut tags: Vec<String> = raw
        .lines()
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .map(str::to_string)
        .collect();
    tags.sort();
    tags.dedup();
    tags
}

fn same_tag_set(left: &[String], right: &[String]) -> bool {
    let mut left = left.to_vec();
    let mut right = right.to_vec();
    left.sort();
    right.sort();
    left.dedup();
    right.dedup();
    left == right
}

async fn edit_item(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Caller(principal): Caller,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<EditItemForm>,
) -> Response {
    if !can_write(&principal) {
        return forbidden(&headers);
    }
    if let Err(response) = load_visible_item(&state, &headers, access, &id).await {
        return response;
    }
    if let Err(response) = require_item_editor_ui(&state, &headers, &principal, &id).await {
        return response;
    }
    let is_curator = can_curate(&principal);

    let title_update = match form.title.as_deref() {
        Some(title) => {
            if let Err(message) = validate_title(title) {
                return rejected(&headers, message);
            }
            Some(title.trim().to_string())
        }
        None => None,
    };
    if let Some(description) = form.description.as_deref()
        && let Err(message) = validate_description(description)
    {
        return rejected(&headers, message);
    }

    let current_tags: Vec<String> = match tags::for_item(&state.pool, &id).await {
        Ok(rows) => rows
            .iter()
            .map(|tag| view::tag_name(&tag.namespace, &tag.value))
            .collect(),
        Err(err) => return core_error_response(&headers, err),
    };
    let mut tag_change: Option<Vec<String>> = None;
    if let Some(raw) = form.tags.as_deref() {
        let requested = parse_tag_list(raw);
        let unchanged = match form.original_tags.as_deref() {
            Some(original) => match serde_json::from_str::<Vec<String>>(original) {
                Ok(original) => same_tag_set(&original, &requested),
                Err(_) => same_tag_set(&current_tags, &requested),
            },
            None => same_tag_set(&current_tags, &requested),
        };
        if !unchanged {
            if !is_curator {
                return forbidden(&headers);
            }
            if requested.iter().any(|tag| tag.contains(',')) {
                return rejected(
                    &headers,
                    "tags containing commas cannot be edited in this form; use the tags API instead",
                );
            }
            let added: Vec<&String> = requested
                .iter()
                .filter(|tag| !current_tags.contains(tag))
                .collect();
            if let Err(message) = validate_tag_count(added.len()) {
                return rejected(&headers, message);
            }
            // Validate only newly added tags: existing metadata may predate
            // the current validator and unchanged tags stay untouched.
            for tag in &added {
                if !tags::valid_tag(tag) {
                    return rejected(
                        &headers,
                        format!("invalid tag {:?}", tag.chars().take(64).collect::<String>()),
                    );
                }
            }
            tag_change = Some(requested);
        }
    }

    let current_collections = match collections::for_item(&state.pool, &id).await {
        Ok(rows) => rows,
        Err(err) => return core_error_response(&headers, err),
    };
    // `None` leaves membership unchanged; `Some(None)` clears it; `Some(Some(id))` selects one.
    let mut collection_change: Option<Option<String>> = None;
    if let Some(raw) = form.collection.as_deref() {
        let raw = raw.trim();
        if raw != "__keep__" {
            let target_is_current = if raw.is_empty() {
                current_collections.is_empty()
            } else {
                current_collections.len() == 1
                    && (current_collections[0].slug == raw || current_collections[0].id == raw)
            };
            if !target_is_current {
                if !is_curator {
                    return forbidden(&headers);
                }
                let target_id = if raw.is_empty() {
                    None
                } else {
                    let found = match collections::resolve_visible(&state.pool, raw, access).await {
                        Ok(found) => found,
                        Err(err) => return core_error_response(&headers, err),
                    };
                    match found {
                        Some(collection) => Some(collection.id),
                        None => return rejected(&headers, "choose a collection that exists"),
                    }
                };
                collection_change = Some(target_id);
            }
        }
    }

    if title_update.is_some() || form.description.is_some() {
        let description = form.description.as_deref();
        match items::update(&state.pool, &id, title_update.as_deref(), description, None).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                return not_found(&headers, None, format!("/items/{id}"));
            }
            Err(err) => return core_error_response(&headers, err),
        }
    }

    if let Some(requested) = tag_change {
        let current_set: std::collections::HashSet<&str> =
            current_tags.iter().map(String::as_str).collect();
        let requested_set: std::collections::HashSet<&str> =
            requested.iter().map(String::as_str).collect();
        for old in &current_tags {
            if !requested_set.contains(old.as_str())
                && let Err(err) = tags::untag_item(&state.pool, &id, old).await
            {
                return core_error_response(&headers, err);
            }
        }
        for new in &requested {
            if !current_set.contains(new.as_str())
                && let Err(err) = tags::tag_item(&state.pool, &id, new).await
            {
                return core_error_response(&headers, err);
            }
        }
        if let Err(err) = search::refresh_item(&state.pool, &id).await {
            return core_error_response(&headers, err);
        }
    }

    if let Some(target_id) = collection_change {
        for current in &current_collections {
            if target_id.as_deref() != Some(current.id.as_str())
                && let Err(err) = collections::detach_item(&state.pool, &id, &current.id).await
            {
                return core_error_response(&headers, err);
            }
        }
        if let Some(target) = target_id.as_deref()
            && !current_collections
                .iter()
                .any(|current| current.id == target)
            && let Err(err) = collections::attach_item(&state.pool, &id, target).await
        {
            return core_error_response(&headers, err);
        }
        if let Err(err) = search::refresh_item(&state.pool, &id).await {
            return core_error_response(&headers, err);
        }
    }

    Redirect::to(&format!("/items/{id}")).into_response()
}

#[derive(Deserialize)]
struct ConfirmForm {
    #[serde(default)]
    confirm: Option<String>,
}

async fn delete_item(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Caller(principal): Caller,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<ConfirmForm>,
) -> Response {
    if !can_write(&principal) {
        return forbidden(&headers);
    }
    if let Err(response) = load_visible_item(&state, &headers, access, &id).await {
        return response;
    }
    if let Err(response) = require_item_editor_ui(&state, &headers, &principal, &id).await {
        return response;
    }
    if form.confirm.as_deref() != Some("yes") {
        return rejected(
            &headers,
            "Tick the confirmation checkbox to delete this item. The delete is a soft delete; stored bytes are retained.",
        );
    }
    match items::soft_delete(&state.pool, &id).await {
        Ok(()) => Redirect::to("/").into_response(),
        Err(err) => core_error_response(&headers, err),
    }
}

async fn pin_item(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Caller(principal): Caller,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !can_curate(&principal) {
        return forbidden(&headers);
    }
    if let Err(response) = load_visible_item(&state, &headers, access, &id).await {
        return response;
    }
    match items::set_pinned(&state.pool, &id, true).await {
        Ok(()) => Redirect::to(&format!("/items/{id}")).into_response(),
        Err(err) => core_error_response(&headers, err),
    }
}

async fn unpin_item(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Caller(principal): Caller,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !can_curate(&principal) {
        return forbidden(&headers);
    }
    if let Err(response) = load_visible_item(&state, &headers, access, &id).await {
        return response;
    }
    match items::set_pinned(&state.pool, &id, false).await {
        Ok(()) => Redirect::to(&format!("/items/{id}")).into_response(),
        Err(err) => core_error_response(&headers, err),
    }
}

#[derive(serde::Deserialize)]
struct ArchiveDoc {
    #[serde(default)]
    entries: Vec<ArchiveEntryDoc>,
    #[serde(default)]
    truncated: bool,
}

#[derive(serde::Deserialize)]
struct ArchiveEntryDoc {
    path: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    is_dir: bool,
    #[serde(default)]
    depth: usize,
}

#[derive(serde::Deserialize)]
struct EpubDoc {
    #[serde(default)]
    chapters: Vec<EpubChapterDoc>,
}

#[derive(serde::Deserialize)]
struct EpubChapterDoc {
    title: String,
    href: String,
    #[serde(default)]
    truncated: bool,
}

async fn record_text(record: &localwayback_preview::DerivativeRecord) -> Option<String> {
    if let Some(text) = &record.text {
        return Some(text.clone());
    }
    const CAP: u64 = 4 * 1024 * 1024;
    let meta = tokio::fs::metadata(&record.path).await.ok()?;
    if meta.len() > CAP {
        return None;
    }
    tokio::fs::read_to_string(&record.path).await.ok()
}

fn listing_thumb_kind(
    record: &localwayback_core::repos::items::ItemRecord,
) -> Option<(&'static str, Kind)> {
    let media = record.media_kind.as_deref().unwrap_or("other");
    let mime = record.mime.as_deref().unwrap_or("");
    let ext = record
        .original_filename
        .as_deref()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    match media {
        "image" => Some(("thumb256", Kind::ImageThumb256)),
        "video" => Some(("poster", Kind::VideoPoster)),
        "document" if mime == "application/pdf" || ext == "pdf" => {
            Some(("pdf_page1", Kind::PdfPage1))
        }
        _ => None,
    }
}

/// At most this many new preview jobs a single listing render may enqueue.
const LISTING_THUMB_ENQUEUE_CAP: usize = 8;

async fn cached_listing_thumb(
    state: &AppState,
    record: &localwayback_core::repos::items::ItemRecord,
) -> Option<String> {
    let previews = state.previews.as_ref()?;
    let blob_hash = record.primary_blob_hash.as_deref()?;
    let (api_kind, kind) = listing_thumb_kind(record)?;
    cached_kind(previews, blob_hash, kind)
        .await
        .map(|_| format!("/api/v1/items/{}/preview/{api_kind}", record.id))
}

async fn maybe_enqueue_listing_thumb(
    state: &AppState,
    record: &localwayback_core::repos::items::ItemRecord,
    budget: &mut usize,
) {
    if *budget == 0 {
        return;
    }
    let Some(previews) = state.previews.as_ref() else {
        return;
    };
    let Some(blob_hash) = record.primary_blob_hash.as_deref() else {
        return;
    };
    let Some((api_kind, kind)) = listing_thumb_kind(record) else {
        return;
    };
    if previews.failed(blob_hash, kind).await {
        return;
    }
    let Some(queue) = state.jobs.as_ref() else {
        return;
    };
    let dedupe_key = format!("listing_thumb:{}:{}", record.id, api_kind);
    let payload = serde_json::json!({
        "item_id": record.id,
        "blob_hash": blob_hash,
        "kind": api_kind,
    });
    match queue
        .enqueue_deduped("preview_render", &payload, 20, &dedupe_key)
        .await
    {
        Ok((_id, true)) => *budget -= 1,
        Ok((_id, false)) => {}
        Err(err) => {
            tracing::warn!(item = %record.id, error = %err, "could not enqueue listing preview_render");
        }
    }
}

async fn item_views(
    state: &AppState,
    records: &[localwayback_core::repos::items::ItemRecord],
) -> Vec<ItemView> {
    let cached = futures::future::join_all(
        records
            .iter()
            .map(|record| cached_listing_thumb(state, record)),
    )
    .await;
    let mut views = Vec::with_capacity(records.len());
    let mut budget = LISTING_THUMB_ENQUEUE_CAP;
    for (record, thumb) in records.iter().zip(cached) {
        let mut view = ItemView::from_record(record);
        if thumb.is_none() {
            maybe_enqueue_listing_thumb(state, record, &mut budget).await;
        }
        view.thumb = thumb;
        views.push(view);
    }
    views
}

async fn cached_kind(
    previews: &localwayback_preview::PreviewService,
    blob_hash: &str,
    kind: Kind,
) -> Option<localwayback_preview::DerivativeRecord> {
    match previews.cached(blob_hash, kind).await {
        Ok(record) => record,
        Err(PreviewError::InvalidHash(_)) => None,
        Err(err) => {
            tracing::warn!(blob = %blob_hash, kind = %kind.as_str(), error = %err, "preview cache lookup failed");
            None
        }
    }
}

async fn load_preview(
    state: &AppState,
    blob_hash: Option<&str>,
    record: &localwayback_core::repos::items::ItemRecord,
) -> view::PreviewView {
    let (Some(previews), Some(blob_hash)) = (&state.previews, blob_hash) else {
        return view::PreviewView::none();
    };
    let media = record.media_kind.as_deref().unwrap_or("other");
    let mime = record.mime.as_deref().unwrap_or("");
    let filename = record.original_filename.as_deref();
    let ext = filename
        .and_then(|name| {
            name.rsplit_once('.')
                .map(|(_, ext)| ext.to_ascii_lowercase())
        })
        .unwrap_or_default();

    match media {
        "image" => {
            let large = cached_kind(previews, blob_hash, Kind::ImageThumb1024).await;
            let small = cached_kind(previews, blob_hash, Kind::ImageThumb256).await;
            match large {
                Some(img) => {
                    let id = &record.id;
                    view::PreviewView {
                        state: "image".to_string(),
                        thumb1024: Some(format!("/api/v1/items/{id}/preview/thumb1024")),
                        thumb256: small.map(|_| format!("/api/v1/items/{id}/preview/thumb256")),
                        width: img.width,
                        height: img.height,
                        ..view::PreviewView::default()
                    }
                }
                None => view::PreviewView::none(),
            }
        }
        _ => load_more_preview(previews, blob_hash, record, media, mime, &ext).await,
    }
}

async fn load_more_preview(
    previews: &localwayback_preview::PreviewService,
    blob_hash: &str,
    record: &localwayback_core::repos::items::ItemRecord,
    media: &str,
    mime: &str,
    ext: &str,
) -> view::PreviewView {
    let id = record.id.clone();
    let url = |kind: &str| format!("/api/v1/items/{id}/preview/{kind}");
    match media {
        "video" => match cached_kind(previews, blob_hash, Kind::VideoPoster).await {
            Some(poster) => view::PreviewView {
                state: "video".to_string(),
                poster: Some(url("poster")),
                width: poster.width,
                height: poster.height,
                ..view::PreviewView::default()
            },
            None => view::PreviewView::none(),
        },
        "audio" => match cached_kind(previews, blob_hash, Kind::AudioWaveform).await {
            Some(wave) => view::PreviewView {
                state: "audio".to_string(),
                waveform: Some(url("waveform")),
                width: wave.width,
                height: wave.height,
                ..view::PreviewView::default()
            },
            None => view::PreviewView::none(),
        },
        "archive" => match cached_kind(previews, blob_hash, Kind::ArchiveTree).await {
            Some(tree) => {
                let doc = record_text(&tree)
                    .await
                    .and_then(|text| serde_json::from_str::<ArchiveDoc>(&text).ok());
                match doc {
                    Some(doc) => view::PreviewView {
                        state: "archive".to_string(),
                        truncated: doc.truncated,
                        entries: doc
                            .entries
                            .into_iter()
                            .map(|entry| view::PreviewEntryView {
                                path: entry.path,
                                size: view::format_bytes(
                                    i64::try_from(entry.size).unwrap_or(i64::MAX),
                                ),
                                is_dir: entry.is_dir,
                                depth: entry.depth,
                            })
                            .collect(),
                        ..view::PreviewView::default()
                    },
                    None => view::PreviewView::none(),
                }
            }
            None => view::PreviewView::none(),
        },
        "document" | "text" | "code" | "markdown" | "webpage" => {
            if media == "document"
                && (mime == "application/pdf" || ext == "pdf")
                && let Some(page) = cached_kind(previews, blob_hash, Kind::PdfPage1).await
            {
                return view::PreviewView {
                    state: "pdf".to_string(),
                    pdf_page: Some(url("pdf_page1")),
                    width: page.width,
                    height: page.height,
                    ..view::PreviewView::default()
                };
            }
            if let Some(epub) = cached_kind(previews, blob_hash, Kind::EpubContent).await {
                let doc = record_text(&epub)
                    .await
                    .and_then(|text| serde_json::from_str::<EpubDoc>(&text).ok());
                if let Some(doc) = doc {
                    return view::PreviewView {
                        state: "epub".to_string(),
                        chapters: doc
                            .chapters
                            .into_iter()
                            .map(|chapter| view::PreviewChapterView {
                                title: chapter.title,
                                href: chapter.href,
                                truncated: chapter.truncated,
                            })
                            .collect(),
                        ..view::PreviewView::default()
                    };
                }
            }
            let text = if let Some(hit) =
                cached_kind(previews, blob_hash, Kind::TextHighlight).await
            {
                Some(hit)
            } else if let Some(md) = cached_kind(previews, blob_hash, Kind::MarkdownHtml).await {
                Some(md)
            } else {
                cached_kind(previews, blob_hash, Kind::PdfText).await
            };
            match text {
                Some(text) => view::PreviewView {
                    state: "text".to_string(),
                    text: Some(url("text")),
                    truncated: text
                        .meta
                        .get("truncated")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false),
                    ..view::PreviewView::default()
                },
                None => view::PreviewView::none(),
            }
        }
        _ => view::PreviewView::none(),
    }
}

async fn collections_page(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Caller(principal): Caller,
    headers: HeaderMap,
    Query(query): Query<ThemeQuery>,
) -> Response {
    let result: Result<_, localwayback_core::CoreError> = async {
        let all = collections::list_with_counts(&state.pool, access).await?;
        let mut recent = items::list(&state.pool, &Default::default(), None, 64, access).await?;
        // Crawl runs and manifests are real archived blobs, but they are
        // plumbing; the user-facing crawl surface is /web. Keep the home
        // "Recently added" strip for uploaded and imported content.
        recent.items.retain(|item| item.origin != "crawl");
        recent.items.truncate(8);
        let total: i64 = all.iter().map(|collection| collection.count).sum();
        Ok((all, recent, total))
    }
    .await;

    let (all, recent, total) = match result {
        Ok(values) => values,
        Err(err) => return internal(err),
    };
    let mut tree: Vec<view::CollectionView> =
        all.iter().map(view::CollectionView::from_summary).collect();
    for (collection, summary) in tree.iter_mut().zip(all.iter()) {
        collection.depth = view::collection_depth(summary, &all);
    }
    let mut collections = tree.clone();
    collections.sort_by(|left, right| {
        right
            .count
            .cmp(&left.count)
            .then_with(|| left.name.cmp(&right.name))
    });

    render(CollectionsPage {
        theme: theme::resolve(&headers, query.theme.as_deref()),
        nav: "browse",
        tree,
        collections,
        recent: item_views(&state, &recent.items).await,
        total: view::format_count(total),
        can_write: can_write(&principal),
        can_curate: can_curate(&principal),
    })
}

#[derive(Deserialize)]
struct NewCollectionForm {
    name: String,
    #[serde(default)]
    slug: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    visibility: Option<String>,
}

#[derive(Deserialize)]
struct EditCollectionForm {
    name: String,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Deserialize)]
struct CollectionVisibilityForm {
    visibility: String,
}

fn slugify(name: &str) -> String {
    let mut out = String::new();
    let mut separator = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            if separator && !out.is_empty() {
                out.push('-');
            }
            separator = false;
            out.push(ch.to_ascii_lowercase());
        } else {
            separator = true;
        }
    }
    out.truncate(64);
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn parse_collection_visibility(value: Option<&str>) -> Result<String, &'static str> {
    let value = value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("public");
    value
        .parse::<Visibility>()
        .map(|visibility| visibility.as_str().to_string())
        .map_err(|_| "visibility must be public, unlisted or private")
}

async fn find_collection(
    state: &AppState,
    key: &str,
) -> Result<Option<collections::CollectionRecord>, localwayback_core::CoreError> {
    collections::resolve(&state.pool, key).await
}

async fn create_collection(
    State(state): State<Arc<AppState>>,
    Caller(principal): Caller,
    headers: HeaderMap,
    Form(form): Form<NewCollectionForm>,
) -> Response {
    if !can_write(&principal) {
        return forbidden(&headers);
    }
    let name = form.name.trim();
    if let Err(message) = validate_collection_name(name) {
        return rejected(&headers, message);
    }
    let slug = match form.slug.as_deref().map(str::trim) {
        Some(value) if !value.is_empty() => value.to_string(),
        _ => slugify(name),
    };
    if slug.is_empty() {
        return rejected(
            &headers,
            "enter a slug: the name has no ASCII letters or digits to derive one from",
        );
    }
    if !collections::valid_slug(&slug) {
        return rejected(
            &headers,
            "slug must be 1..=64 lower-case letters, digits or '-'; leave it blank to derive one from the name",
        );
    }
    let visibility = match parse_collection_visibility(form.visibility.as_deref()) {
        Ok(value) => value,
        Err(message) => return rejected(&headers, message),
    };
    if visibility != "public" && !can_curate(&principal) {
        return forbidden(&headers);
    }
    let description = form
        .description
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let id =
        match collections::create(&state.pool, &slug, name, description, None, &visibility).await {
            Ok(id) => id,
            Err(err) => return core_error_response(&headers, err),
        };
    let record = match collections::get(&state.pool, &id).await {
        Ok(Some(record)) => record,
        Ok(None) => return not_found(&headers, None, "/collections".to_string()),
        Err(err) => return core_error_response(&headers, err),
    };
    Redirect::to(&format!("/collections/{}", record.slug)).into_response()
}

async fn edit_collection(
    State(state): State<Arc<AppState>>,
    Caller(principal): Caller,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Form(form): Form<EditCollectionForm>,
) -> Response {
    if !can_curate(&principal) {
        return forbidden(&headers);
    }
    let found = match find_collection(&state, &slug).await {
        Ok(Some(found)) => found,
        Ok(None) => return not_found(&headers, None, format!("/collections/{slug}")),
        Err(err) => return core_error_response(&headers, err),
    };
    let name = form.name.trim();
    if let Err(message) = validate_collection_name(name) {
        return rejected(&headers, message);
    }
    let description = form.description.as_deref().map(str::trim);
    match collections::update(
        &state.pool,
        &found.id,
        Some(name),
        description,
        None,
        None,
        None,
    )
    .await
    {
        Ok(Some(_)) => Redirect::to(&format!("/collections/{}", found.slug)).into_response(),
        Ok(None) => not_found(&headers, None, format!("/collections/{}", found.slug)),
        Err(err) => core_error_response(&headers, err),
    }
}

async fn set_collection_visibility(
    State(state): State<Arc<AppState>>,
    Caller(principal): Caller,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Form(form): Form<CollectionVisibilityForm>,
) -> Response {
    if !can_curate(&principal) {
        return forbidden(&headers);
    }
    let found = match find_collection(&state, &slug).await {
        Ok(Some(found)) => found,
        Ok(None) => return not_found(&headers, None, format!("/collections/{slug}")),
        Err(err) => return core_error_response(&headers, err),
    };
    let visibility = match parse_collection_visibility(Some(&form.visibility)) {
        Ok(value) => value,
        Err(message) => return rejected(&headers, message),
    };
    match collections::update(
        &state.pool,
        &found.id,
        None,
        None,
        None,
        None,
        Some(&visibility),
    )
    .await
    {
        Ok(Some(_)) => Redirect::to(&format!("/collections/{}", found.slug)).into_response(),
        Ok(None) => not_found(&headers, None, format!("/collections/{}", found.slug)),
        Err(err) => core_error_response(&headers, err),
    }
}

async fn delete_collection(
    State(state): State<Arc<AppState>>,
    Caller(principal): Caller,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Form(form): Form<ConfirmForm>,
) -> Response {
    if !can_curate(&principal) {
        return forbidden(&headers);
    }
    let found = match find_collection(&state, &slug).await {
        Ok(Some(found)) => found,
        Ok(None) => return not_found(&headers, None, format!("/collections/{slug}")),
        Err(err) => return core_error_response(&headers, err),
    };
    if form.confirm.as_deref() != Some("yes") {
        return rejected(
            &headers,
            "Tick the confirmation checkbox to delete this collection. Only the collection is removed; items are never deleted, and the collection must have no items or child collections.",
        );
    }
    match collections::delete(&state.pool, &found.id).await {
        Ok(true) => Redirect::to("/collections").into_response(),
        Ok(false) => not_found(&headers, None, format!("/collections/{}", found.slug)),
        Err(err) => core_error_response(&headers, err),
    }
}

async fn collection_page(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Caller(principal): Caller,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Query(query): Query<ThemeQuery>,
) -> Response {
    let result: Result<_, localwayback_core::CoreError> = async {
        let Some(found) = collections::resolve_visible(&state.pool, &slug, access).await? else {
            return Ok(None);
        };
        let ancestors = collections::ancestors(&state.pool, &found.id).await?;
        let all = collections::list_with_counts(&state.pool, access).await?;
        let children = all
            .iter()
            .filter(|candidate| candidate.parent_id.as_deref() == Some(found.id.as_str()))
            .map(view::CollectionView::from_summary)
            .collect::<Vec<_>>();
        let items = items::list_by_collection(&state.pool, &found.id, 50, 0, access).await?;
        let origins = items::count_by_origin_in_collection(&state.pool, &found.id, access).await?;
        let count = all
            .iter()
            .find(|candidate| candidate.id == found.id)
            .map(|candidate| candidate.count)
            .unwrap_or(items.len() as i64);
        let bytes = all
            .iter()
            .find(|candidate| candidate.id == found.id)
            .map(|candidate| candidate.bytes)
            .unwrap_or(0);
        Ok(Some((
            found, ancestors, children, items, origins, count, bytes,
        )))
    }
    .await;

    let (found, ancestors, children, items, origins, count, bytes) = match result {
        Ok(Some(values)) => values,
        Ok(None) => {
            return not_found(
                &headers,
                query.theme.as_deref(),
                format!("/collections/{slug}"),
            );
        }
        Err(err) => return internal(err),
    };

    let item_list = item_views(&state, &items).await;
    let detail = view::CollectionDetail {
        collection: view::CollectionView {
            slug: found.slug.clone(),
            name: found.name.clone(),
            description: found.description.clone().unwrap_or_default(),
            count,
            count_label: view::format_count(count),
            bytes,
            bytes_label: view::format_bytes(bytes),
            parent_id: found.parent_id.clone(),
            default_tier: found.default_tier.clone(),
            depth: ancestors.len().saturating_sub(1),
        },
        parents: ancestors
            .iter()
            .filter(|parent| parent.id != found.id)
            .map(view::collection_link)
            .collect(),
        children,
        items: item_list,
        origins: origins
            .iter()
            .map(|stat| view::OriginView::from_stat(stat, count))
            .collect(),
        item_count: count,
        item_count_label: view::format_count(count),
        total_bytes: view::format_bytes(bytes),
        visibility: found.visibility.clone(),
        can_curate: can_curate(&principal),
    };

    render(CollectionPage {
        theme: theme::resolve(&headers, query.theme.as_deref()),
        nav: "browse",
        detail,
    })
}

async fn tag_page(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    headers: HeaderMap,
    Path(tag): Path<String>,
    Query(query): Query<ThemeQuery>,
) -> Response {
    let (namespace, value) = tags::split_tag(&tag);
    let result: Result<_, localwayback_core::CoreError> = async {
        let Some(_found) = tags::get_by_name(&state.pool, namespace, value).await? else {
            return Ok(None);
        };
        // A tag only attached to items this caller cannot list does not exist for them.
        let count = tags::item_count(&state.pool, namespace, value, access).await?;
        if count == 0 && !access.is_privileged() {
            return Ok(None);
        }
        let related = tags::co_occurring(&state.pool, namespace, value, 24, access).await?;
        let filter = items::ItemFilter {
            tag: Some((namespace.to_string(), value.to_string())),
            ..Default::default()
        };
        let page = items::list(&state.pool, &filter, None, 50, access).await?;
        let tag_view = view::TagView {
            name: view::tag_name(namespace, value),
            namespace: namespace.to_string(),
            value: value.to_string(),
            count,
            count_label: view::format_count(count),
        };
        Ok(Some((tag_view, page.items, related)))
    }
    .await;

    let (tag_view, items, related) = match result {
        Ok(Some(values)) => values,
        Ok(None) => return not_found(&headers, query.theme.as_deref(), format!("/tags/{tag}")),
        Err(err) => return internal(err),
    };

    let item_list = item_views(&state, &items).await;
    render(TagPage {
        theme: theme::resolve(&headers, query.theme.as_deref()),
        nav: "browse",
        tag: tag_view,
        items: item_list,
        related: related.iter().map(view::TagView::from_count).collect(),
    })
}

// -------------------------------------------------------------------- export

#[derive(Debug, Clone)]
pub struct ExportScopeOption {
    pub value: String,
    pub label: String,
    pub meta: String,
    pub selected: bool,
}

#[derive(Debug, Clone)]
pub struct ExportFormatOption {
    pub value: &'static str,
    pub name: &'static str,
    pub hint: &'static str,
    pub selected: bool,
}

#[derive(Debug, Clone)]
pub struct ExportRunView {
    pub name: String,
    pub meta: String,
    pub kind: &'static str,
    pub label: &'static str,
    pub download: Option<String>,
}

#[derive(Template)]
#[template(path = "reader/export.html")]
struct ExportPage {
    theme: &'static str,
    nav: &'static str,
    scopes: Vec<ExportScopeOption>,
    formats: Vec<ExportFormatOption>,
    estimate_items: String,
    estimate_bytes: String,
    recent: Vec<ExportRunView>,
    preview: String,
    created: bool,
}

#[derive(Deserialize)]
pub struct ExportQuery {
    theme: Option<String>,
    scope: Option<String>,
    format: Option<String>,
    created: Option<String>,
}

#[derive(Deserialize)]
pub struct ExportCreateForm {
    scope: String,
    format: String,
}

fn ui_scope(value: &str) -> Option<ExportScope> {
    let value = value.trim();
    if value.is_empty() || value == "archive" {
        return Some(ExportScope::Archive);
    }
    if let Some(slug) = value.strip_prefix("collection:") {
        return Some(ExportScope::Collection {
            id: slug.to_string(),
        });
    }
    if let Some(id) = value.strip_prefix("item:") {
        return Some(ExportScope::Item { id: id.to_string() });
    }
    None
}

fn ui_format(value: Option<&str>) -> ExportFormat {
    match value {
        Some("jsonl") => ExportFormat::Jsonl,
        _ => ExportFormat::Bagit,
    }
}

fn export_service(state: &AppState) -> Arc<ExportService> {
    ExportService::new(
        state.pool.clone(),
        state.router.clone(),
        state.data_dir.clone(),
    )
}

async fn export_page(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    headers: HeaderMap,
    Query(query): Query<ExportQuery>,
) -> Response {
    let service = export_service(&state);
    // No ?scope= means "the whole archive"; an explicit but unknown scope is
    // a 404 rather than a silent fallback.
    let requested = match query.scope.as_deref() {
        None => ExportScope::Archive,
        Some(raw) => match ui_scope(raw) {
            Some(scope) => scope,
            None => {
                return not_found(
                    &headers,
                    query.theme.as_deref(),
                    "/export?scope=unknown".to_string(),
                );
            }
        },
    };
    let scope = match service.normalize_scope(&requested).await {
        Ok(scope) => scope,
        Err(_) => {
            return not_found(
                &headers,
                query.theme.as_deref(),
                "/export?scope=unknown".to_string(),
            );
        }
    };
    let format = ui_format(query.format.as_deref());

    let recent_rows = match service.recent(12).await {
        Ok(rows) => rows,
        Err(err) => return internal(err),
    };
    let archive_estimate = match service
        .estimate(&ExportScope::Archive, ExportFormat::Bagit)
        .await
    {
        Ok(estimate) => estimate,
        Err(err) => return internal(err),
    };
    let estimate = match service.estimate(&scope, format).await {
        Ok(estimate) => estimate,
        Err(err) => return internal(err),
    };
    let collections = match collections::list_with_counts(&state.pool, access).await {
        Ok(rows) => rows,
        Err(err) => return internal(err),
    };

    let selected_scope = match &scope {
        ExportScope::Archive => "archive".to_string(),
        ExportScope::Collection { id } => {
            let slug = collections
                .iter()
                .find(|collection| collection.id == *id)
                .map(|collection| collection.slug.clone())
                .unwrap_or_else(|| id.clone());
            format!("collection:{slug}")
        }
        ExportScope::Item { id } => format!("item:{id}"),
    };

    let mut scopes = vec![ExportScopeOption {
        value: "archive".to_string(),
        label: "Whole archive".to_string(),
        meta: format!(
            "{} items · {}",
            view::format_count(archive_estimate.items),
            view::format_bytes(archive_estimate.bytes)
        ),
        selected: matches!(scope, ExportScope::Archive),
    }];
    for collection in &collections {
        let value = format!("collection:{}", collection.slug);
        scopes.push(ExportScopeOption {
            selected: selected_scope == value,
            value,
            label: format!("Collection · {}", collection.name),
            meta: format!(
                "{} items · {}",
                view::format_count(collection.count),
                view::format_bytes(collection.bytes)
            ),
        });
    }

    let formats = [ExportFormat::Bagit, ExportFormat::Jsonl]
        .into_iter()
        .map(|candidate| ExportFormatOption {
            value: candidate.as_str(),
            name: match candidate {
                ExportFormat::Bagit => "BagIt 1.0",
                ExportFormat::Jsonl => "JSONL metadata",
            },
            hint: match candidate {
                ExportFormat::Bagit => "Files plus manifest-sha256, bag-info with source organisation and external identifier. The safe default for handing data to another institution.",
                ExportFormat::Jsonl => "Metadata, provenance and file references only. No payload; useful for catalogues and re-ingest elsewhere.",
            },
            selected: candidate == format,
        })
        .collect();

    let preview = match format {
        ExportFormat::Bagit => format!(
            "bagit.txt\nbag-info.txt\nmanifest-sha256.txt        {} lines\ndata/items/<id>/<filename>  {}\ndata/manifests/provenance.jsonl  {} lines",
            estimate.items + 1,
            view::format_bytes(estimate.bytes),
            estimate.items
        ),
        ExportFormat::Jsonl => format!(
            "items.jsonl  {} lines · {}",
            view::format_count(estimate.items),
            view::format_bytes(estimate.bytes)
        ),
    };

    let recent = recent_rows
        .iter()
        .map(|record| {
            let (kind, label) = match record.state.as_str() {
                "succeeded" => ("ok", "ready"),
                "failed" => ("bad", "failed"),
                "cancelled" => ("none", "cancelled"),
                "running" => ("run", "building"),
                _ => ("warn", "queued"),
            };
            ExportRunView {
                name: format!("{} · {}", record.scope_label, record.format),
                meta: format!(
                    "{} items · {} · {}",
                    view::format_count(record.item_count),
                    view::format_bytes(record.bytes),
                    view::format_date(record.created_at)
                ),
                kind,
                label,
                download: (record.state == "succeeded")
                    .then(|| format!("/api/v1/exports/{}/download", record.id)),
            }
        })
        .collect();

    render(ExportPage {
        theme: theme::resolve(&headers, query.theme.as_deref()),
        nav: "browse",
        scopes,
        formats,
        estimate_items: view::format_count(estimate.items),
        estimate_bytes: view::format_bytes(estimate.bytes),
        recent,
        preview,
        created: query.created.is_some(),
    })
}

async fn create_export(
    State(state): State<Arc<AppState>>,
    Form(form): Form<ExportCreateForm>,
) -> Response {
    let Some(scope) = ui_scope(&form.scope) else {
        return (
            StatusCode::BAD_REQUEST,
            "unknown export scope; choose the archive or a collection\n",
        )
            .into_response();
    };
    let format = match form.format.as_str() {
        "bagit" => ExportFormat::Bagit,
        "jsonl" => ExportFormat::Jsonl,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                "unknown export format; choose bagit or jsonl\n",
            )
                .into_response();
        }
    };
    let Some(queue) = state.jobs.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "the job queue is not running in this process\n",
        )
            .into_response();
    };
    let service = export_service(&state);
    match service.queue(&*queue, &scope, format).await {
        Ok(record) => Redirect::to(&format!("/export?created={}", record.id)).into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            format!("export could not start: {err}\n"),
        )
            .into_response(),
    }
}

/// HTML fallback for unmatched routes.
pub async fn fallback(headers: HeaderMap, uri: axum::http::Uri) -> Response {
    let requested = uri.query().and_then(|query| {
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix("theme="))
    });
    not_found(&headers, requested, uri.path().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_params_href_keeps_filters_and_encodes_values() {
        let params = SearchParams {
            q: "a b&c".to_string(),
            origin: Some("ia_item".to_string()),
            media_kind: Some("text".to_string()),
            tag: Some("ns:a b".to_string()),
            collection: Some("col/1".to_string()),
            saved: Some("id&1".to_string()),
        };
        let href = params.href();
        assert_eq!(
            href,
            "/search?q=a+b%26c&origin=ia_item&media_kind=text&tag=ns%3Aa+b&collection=col%2F1&saved=id%261"
        );
        let toggled = params.toggle_origin("ia_item");
        assert!(
            !toggled.contains("origin=ia_item") && toggled.contains("media_kind=text"),
            "{toggled}"
        );
        assert!(toggled.contains("tag=ns%3Aa+b"), "{toggled}");
        assert!(toggled.contains("collection=col%2F1"), "{toggled}");
        assert!(!toggled.contains("saved="), "{toggled}");
        let page = params.page_href(20, 10);
        assert!(page.ends_with("&offset=20&limit=10"), "{page}");
    }
}
