//! Reader collection and item management forms: real SQLite rows, permission
//! enforcement matching the JSON API, and the UI affordances hidden from
//! read-only callers.

use std::collections::HashSet;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use http_body_util::BodyExt;
use localwayback_app::AppState;
use localwayback_auth::{AuthPrincipal, AuthVia};
use localwayback_core::domain::UserRole;
use localwayback_core::repos::{collections, items, tags, users};
use localwayback_ingest::IngestService;
use localwayback_testing::test_env;
use tower::ServiceExt;

struct Env {
    _dir: tempfile::TempDir,
    state: Arc<AppState>,
}

async fn env() -> Env {
    let test = test_env().await;
    let ingest = IngestService::new(
        test.pool.clone(),
        test.router.clone(),
        &test.config.storage.data_dir,
        test.config.uploads.clone(),
    )
    .expect("ingest");
    let state = AppState::new(
        test.pool.clone(),
        test.router.clone(),
        ingest,
        Arc::new(test.config.clone()),
        test.config.storage.data_dir.clone(),
        false,
        None,
        None,
    );
    Env {
        _dir: test.dir,
        state,
    }
}

fn principal(role: UserRole, user_id: Option<&str>) -> AuthPrincipal {
    AuthPrincipal {
        authenticated: true,
        user_id: user_id.map(str::to_string),
        name: user_id.unwrap_or("user").to_string(),
        role,
        scopes: None,
        via: AuthVia::Bearer,
        csrf: None,
    }
}

async fn add_user(state: &AppState, name: &str, role: &str) -> String {
    users::create(&state.pool, name, None, role)
        .await
        .expect("create user")
}

async fn send(
    state: &Arc<AppState>,
    method: &str,
    path: &str,
    caller: Option<AuthPrincipal>,
    body: Option<&str>,
) -> (StatusCode, HeaderMap, String) {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(caller) = caller {
        builder = builder.extension(caller);
    }
    let body = match body {
        Some(body) => {
            builder = builder.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let response = localwayback_ui::router(state.clone())
        .oneshot(builder.body(body).expect("request"))
        .await
        .expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    (status, headers, String::from_utf8_lossy(&bytes).to_string())
}

fn location(headers: &HeaderMap) -> String {
    headers
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

async fn get_collection(state: &AppState, slug: &str) -> collections::CollectionRecord {
    collections::get_by_slug(&state.pool, slug)
        .await
        .expect("collection query")
        .expect("collection exists")
}

async fn seed_item(state: &AppState, title: &str, owner: Option<&str>) -> String {
    let mut item = items::NewItem::new(title, "upload", "upload");
    item.description = Some("Original description".to_string());
    let id = items::insert(&state.pool, &item).await.expect("item");
    if let Some(owner) = owner {
        items::set_created_by(&state.pool, &id, owner)
            .await
            .expect("owner");
    }
    id
}

#[tokio::test]
async fn collections_can_be_created_edited_re_visibility_and_deleted() {
    let env = env().await;
    let state = &env.state;
    let uploader = principal(
        UserRole::Uploader,
        Some(&add_user(state, "up", "uploader").await),
    );
    let curator = principal(
        UserRole::Curator,
        Some(&add_user(state, "cur", "curator").await),
    );

    let (status, _, html) = send(state, "GET", "/collections", Some(uploader.clone()), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("id=\"new-collection\""), "{html}");
    assert!(html.contains("action=\"/collections\""), "{html}");
    assert!(html.contains("name=\"slug\""), "{html}");
    assert!(
        html.contains("data-slug-source=\"collection-name\""),
        "{html}"
    );
    assert!(html.contains("name=\"visibility\""), "{html}");

    // The home empty state points at the real form instead of the API.
    let (status, _, home) = send(state, "GET", "/", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(home.contains("/collections#new-collection"), "{home}");
    assert!(!home.contains("Create one through the API"), "{home}");

    // A read-only caller sees the page without the form.
    let viewer = principal(
        UserRole::Viewer,
        Some(&add_user(state, "read", "viewer").await),
    );
    let (status, _, html) = send(state, "GET", "/collections", Some(viewer), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!html.contains("id=\"new-collection\""), "{html}");

    // Create with a blank slug: it is derived from the name. Uploaders may
    // create collections, matching POST /api/v1/collections.
    let (status, headers, body) = send(
        state,
        "POST",
        "/collections",
        Some(uploader.clone()),
        Some("name=Summer+Photos&slug=&description=Beach+snaps&visibility=private"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    assert_eq!(location(&headers), "/collections/summer-photos");
    let created = get_collection(state, "summer-photos").await;
    assert_eq!(created.name, "Summer Photos");
    assert_eq!(created.description.as_deref(), Some("Beach snaps"));
    assert_eq!(created.visibility, "private");

    // Duplicate slug is a conflict, not a duplicate row.
    let (status, _, body) = send(
        state,
        "POST",
        "/collections",
        Some(uploader.clone()),
        Some("name=Again&slug=summer-photos&visibility=public"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    let (status, _, html) = send(
        state,
        "GET",
        "/collections/summer-photos",
        Some(curator.clone()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains("action=\"/collections/summer-photos/edit\""),
        "{html}"
    );
    assert!(
        html.contains("action=\"/collections/summer-photos/visibility\""),
        "{html}"
    );
    assert!(
        html.contains("action=\"/collections/summer-photos/delete\""),
        "{html}"
    );
    assert!(
        html.contains("items themselves are never deleted"),
        "{html}"
    );

    // Edit name and description.
    let (status, headers, body) = send(
        state,
        "POST",
        "/collections/summer-photos/edit",
        Some(curator.clone()),
        Some("name=Summer+1998&description=Updated+description"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    assert_eq!(location(&headers), "/collections/summer-photos");
    let updated = get_collection(state, "summer-photos").await;
    assert_eq!(updated.name, "Summer 1998");
    assert_eq!(updated.description.as_deref(), Some("Updated description"));

    // Visibility control.
    let (status, _, body) = send(
        state,
        "POST",
        "/collections/summer-photos/visibility",
        Some(curator.clone()),
        Some("visibility=public"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    assert_eq!(
        get_collection(state, "summer-photos").await.visibility,
        "public"
    );

    // The uploader can now read the page but sees no management controls.
    let (status, _, html) = send(
        state,
        "GET",
        "/collections/summer-photos",
        Some(uploader.clone()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !html.contains("action=\"/collections/summer-photos/edit\""),
        "{html}"
    );
    assert!(
        !html.contains("action=\"/collections/summer-photos/delete\""),
        "{html}"
    );

    // Deleting needs the confirmation checkbox.
    let (status, _, body) = send(
        state,
        "POST",
        "/collections/summer-photos/delete",
        Some(curator.clone()),
        Some("confirm="),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        get_collection(state, "summer-photos").await.slug,
        "summer-photos"
    );

    // A non-empty collection refuses deletion and keeps its items.
    let item_id = seed_item(state, "Held item", None).await;
    collections::attach_item(&state.pool, &item_id, &created.id)
        .await
        .expect("attach");
    let (status, _, body) = send(
        state,
        "POST",
        "/collections/summer-photos/delete",
        Some(curator.clone()),
        Some("confirm=yes"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        items::get(&state.pool, &item_id)
            .await
            .expect("item")
            .is_some()
    );

    // After detaching the item, delete succeeds and the item still exists.
    collections::detach_item(&state.pool, &item_id, &created.id)
        .await
        .expect("detach");
    let (status, headers, body) = send(
        state,
        "POST",
        "/collections/summer-photos/delete",
        Some(curator),
        Some("confirm=yes"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    assert_eq!(location(&headers), "/collections");
    assert!(
        collections::get_by_slug(&state.pool, "summer-photos")
            .await
            .expect("query")
            .is_none()
    );
    assert!(
        items::get(&state.pool, &item_id)
            .await
            .expect("item")
            .is_some()
    );
}

#[tokio::test]
async fn read_only_and_unrelated_users_are_denied_collection_and_item_mutations() {
    let env = env().await;
    let state = &env.state;
    let viewer = principal(
        UserRole::Viewer,
        Some(&add_user(state, "reader", "viewer").await),
    );
    let owner_id = add_user(state, "owner", "uploader").await;
    let other_id = add_user(state, "other", "uploader").await;
    let owner = principal(UserRole::Uploader, Some(&owner_id));
    let other = principal(UserRole::Uploader, Some(&other_id));
    let curator = principal(
        UserRole::Curator,
        Some(&add_user(state, "curator", "curator").await),
    );

    let collection_id = collections::create(&state.pool, "photos", "Photos", None, None)
        .await
        .expect("collection");
    let item_id = seed_item(state, "Owned item", Some(&owner_id)).await;

    for (method, path, body) in [
        (
            "POST",
            "/collections",
            "name=Denied&slug=denied&visibility=private",
        ),
        (
            "POST",
            "/collections/photos/edit",
            "name=Hacked&description=no",
        ),
        (
            "POST",
            "/collections/photos/visibility",
            "visibility=private",
        ),
        ("POST", "/collections/photos/delete", "confirm=yes"),
        (
            "POST",
            "/items/{id}/edit",
            "title=Hacked&description=no&tags=&collection=",
        ),
        ("POST", "/items/{id}/delete", "confirm=yes"),
        ("POST", "/items/{id}/pin", ""),
        ("POST", "/items/{id}/unpin", ""),
    ] {
        let path = path.replace("{id}", &item_id);
        let (status, _, html) = send(state, method, &path, Some(viewer.clone()), Some(body)).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "viewer {method} {path}: {html}"
        );
    }

    // Nothing changed.
    assert!(
        collections::get_by_slug(&state.pool, "denied")
            .await
            .expect("query")
            .is_none()
    );
    let photos = get_collection(state, "photos").await;
    assert_eq!(photos.id, collection_id);
    assert_eq!(photos.name, "Photos");
    assert_eq!(photos.visibility, "public");
    let item = items::get(&state.pool, &item_id)
        .await
        .expect("item")
        .expect("row");
    assert_eq!(item.title, "Owned item");
    assert!(item.deleted_at.is_none());
    assert!(!*item.pinned);

    // Another uploader cannot edit or delete an item they do not own.
    for (path, body) in [
        (
            format!("/items/{item_id}/edit"),
            "title=Defaced&description=x&tags=&collection=",
        ),
        (format!("/items/{item_id}/delete"), "confirm=yes"),
    ] {
        let (status, _, html) = send(state, "POST", &path, Some(other.clone()), Some(body)).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "other uploader {path}: {html}"
        );
    }

    // The owner uploader sees the edit panel; a viewer/anonymous caller does not.
    let (_, _, html) = send(
        state,
        "GET",
        &format!("/items/{item_id}"),
        Some(owner.clone()),
        None,
    )
    .await;
    assert!(
        html.contains(&format!("action=\"/items/{item_id}/edit\"")),
        "{html}"
    );
    let (_, _, html) = send(
        state,
        "GET",
        &format!("/items/{item_id}"),
        Some(viewer.clone()),
        None,
    )
    .await;
    assert!(
        !html.contains(&format!("action=\"/items/{item_id}/edit\"")),
        "{html}"
    );
    assert!(
        !html.contains(&format!("action=\"/items/{item_id}/delete\"")),
        "{html}"
    );
    let (_, _, html) = send(state, "GET", &format!("/items/{item_id}"), None, None).await;
    assert!(
        !html.contains(&format!("action=\"/items/{item_id}/edit\"")),
        "{html}"
    );

    // The owner may edit title/description and delete their own item.
    let (status, headers, body) = send(
        state,
        "POST",
        &format!("/items/{item_id}/edit"),
        Some(owner),
        Some("title=Owner+rename&description=Owner+desc&tags=&collection="),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    assert_eq!(location(&headers), format!("/items/{item_id}"));
    let item = items::get(&state.pool, &item_id)
        .await
        .expect("item")
        .expect("row");
    assert_eq!(item.title, "Owner rename");

    // Curators can edit other uploaders' items too.
    let (status, _, body) = send(
        state,
        "POST",
        &format!("/items/{item_id}/edit"),
        Some(curator),
        Some("title=Curator+rename&description=Curator+desc&tags=&collection="),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    assert_eq!(
        items::get(&state.pool, &item_id)
            .await
            .expect("item")
            .expect("row")
            .title,
        "Curator rename"
    );
}

#[tokio::test]
async fn item_edit_panel_updates_tags_collection_pin_and_soft_deletes() {
    let env = env().await;
    let state = &env.state;
    let owner_id = add_user(state, "owner", "uploader").await;
    let owner = principal(UserRole::Uploader, Some(&owner_id));
    let curator = principal(
        UserRole::Curator,
        Some(&add_user(state, "curator", "curator").await),
    );

    let photos_id = collections::create(&state.pool, "photos", "Photos", None, None)
        .await
        .expect("photos");
    let docs_id = collections::create(&state.pool, "docs", "Documents", None, None)
        .await
        .expect("docs");
    let item_id = seed_item(state, "Original title", Some(&owner_id)).await;
    tags::tag_item(&state.pool, &item_id, "year:1998")
        .await
        .expect("tag");
    collections::attach_item(&state.pool, &item_id, &photos_id)
        .await
        .expect("attach");

    let (status, _, html) = send(
        state,
        "GET",
        &format!("/items/{item_id}"),
        Some(curator.clone()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("id=\"edit-item\""), "{html}");
    assert!(
        html.contains(&format!("action=\"/items/{item_id}/pin\"")),
        "{html}"
    );
    assert!(
        html.contains(&format!("action=\"/items/{item_id}/delete\"")),
        "{html}"
    );
    assert!(html.contains("value=\"year:1998\""), "{html}");
    assert!(
        html.contains("<option value=\"photos\" selected>Photos</option>"),
        "{html}"
    );

    // The owner sees tags/collection controls but not the curator-only pin button.
    let (_, _, html) = send(
        state,
        "GET",
        &format!("/items/{item_id}"),
        Some(owner.clone()),
        None,
    )
    .await;
    assert!(html.contains("id=\"edit-item\""), "{html}");
    assert!(
        !html.contains(&format!("action=\"/items/{item_id}/pin\"")),
        "{html}"
    );

    // An owner uploader cannot change tags/collection membership; that is curator-only in the API.
    let (status, _, body) = send(
        state,
        "POST",
        &format!("/items/{item_id}/edit"),
        Some(owner.clone()),
        Some("title=Original+title&description=Original+description&tags=year:1999&collection=photos"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, _, body) = send(
        state,
        "POST",
        &format!("/items/{item_id}/pin"),
        Some(owner),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Curator edits title, clears the description, replaces tags and moves collections.
    let (status, headers, body) = send(
        state,
        "POST",
        &format!("/items/{item_id}/edit"),
        Some(curator.clone()),
        Some("title=Curated+title&description=&tags=year:1999,+project:alpha&collection=docs"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    assert_eq!(location(&headers), format!("/items/{item_id}"));
    let item = items::get(&state.pool, &item_id)
        .await
        .expect("item")
        .expect("row");
    assert_eq!(item.title, "Curated title");
    assert_eq!(item.description.as_deref(), Some(""));
    let tag_names: HashSet<String> = tags::for_item(&state.pool, &item_id)
        .await
        .expect("tags")
        .into_iter()
        .map(|tag| {
            if tag.namespace.is_empty() {
                tag.value
            } else {
                format!("{}:{}", tag.namespace, tag.value)
            }
        })
        .collect();
    let expected: HashSet<String> = ["year:1999", "project:alpha"]
        .into_iter()
        .map(str::to_string)
        .collect();
    assert_eq!(tag_names, expected);
    let memberships: Vec<String> = collections::for_item(&state.pool, &item_id)
        .await
        .expect("collections")
        .into_iter()
        .map(|collection| collection.id)
        .collect();
    assert_eq!(memberships, vec![docs_id.clone()]);
    assert_ne!(memberships, vec![photos_id]);

    // Pin and unpin are curator-only controls on the item page.
    let (status, _, body) = send(
        state,
        "POST",
        &format!("/items/{item_id}/pin"),
        Some(curator.clone()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    assert!(
        *items::get(&state.pool, &item_id)
            .await
            .expect("item")
            .expect("row")
            .pinned
    );
    let (_, _, html) = send(
        state,
        "GET",
        &format!("/items/{item_id}"),
        Some(curator.clone()),
        None,
    )
    .await;
    assert!(
        html.contains(&format!("action=\"/items/{item_id}/unpin\"")),
        "{html}"
    );
    let (status, _, body) = send(
        state,
        "POST",
        &format!("/items/{item_id}/unpin"),
        Some(curator.clone()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    assert!(
        !*items::get(&state.pool, &item_id)
            .await
            .expect("item")
            .expect("row")
            .pinned
    );

    // Delete needs confirmation, then soft-deletes.
    let (status, _, body) = send(
        state,
        "POST",
        &format!("/items/{item_id}/delete"),
        Some(curator.clone()),
        Some("confirm="),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        items::get(&state.pool, &item_id)
            .await
            .expect("item")
            .expect("row")
            .deleted_at
            .is_none()
    );
    let (status, headers, body) = send(
        state,
        "POST",
        &format!("/items/{item_id}/delete"),
        Some(curator.clone()),
        Some("confirm=yes"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    assert_eq!(location(&headers), "/");
    assert!(
        items::get(&state.pool, &item_id)
            .await
            .expect("item")
            .expect("row")
            .deleted_at
            .is_some()
    );
    let (status, _, _) = send(
        state,
        "GET",
        &format!("/items/{item_id}"),
        Some(curator),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
