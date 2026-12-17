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
        session_id: None,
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

fn form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| {
            let encode = |value: &str| -> String {
                url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
            };
            format!("{}={}", encode(key), encode(value))
        })
        .collect::<Vec<_>>()
        .join("&")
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
    // Visibility is curator-only; uploaders create public collections.
    assert!(!html.contains("name=\"visibility\""), "{html}");
    let (_, _, curator_html) =
        send(state, "GET", "/collections", Some(curator.clone()), None).await;
    assert!(
        curator_html.contains("name=\"visibility\""),
        "{curator_html}"
    );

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

    // Uploaders cannot choose non-public visibility at creation time.
    for slug in ["uploader-private", "uploader-unlisted"] {
        let visibility = if slug.ends_with("private") {
            "private"
        } else {
            "unlisted"
        };
        let (status, _, body) = send(
            state,
            "POST",
            "/collections",
            Some(uploader.clone()),
            Some(&form(&[
                ("name", "Denied visibility"),
                ("slug", slug),
                ("visibility", visibility),
            ])),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{slug}: {body}");
        assert!(
            collections::get_by_slug(&state.pool, slug)
                .await
                .expect("query")
                .is_none()
        );
    }

    // Blank non-ASCII name cannot derive a slug.
    let (status, _, body) = send(
        state,
        "POST",
        "/collections",
        Some(uploader.clone()),
        Some(&form(&[
            ("name", "日本語"),
            ("slug", ""),
            ("visibility", "public"),
        ])),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("enter a slug"), "{body}");

    // Invalid slug is rejected.
    let (status, _, body) = send(
        state,
        "POST",
        "/collections",
        Some(uploader.clone()),
        Some(&form(&[
            ("name", "Bad slug"),
            ("slug", "Bad Slug"),
            ("visibility", "public"),
        ])),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Create with a blank slug: it is derived from the name, atomically public.
    let (status, headers, body) = send(
        state,
        "POST",
        "/collections",
        Some(uploader.clone()),
        Some("name=Summer+Photos&slug=&description=Beach+snaps"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    assert_eq!(location(&headers), "/collections/summer-photos");
    let created = get_collection(state, "summer-photos").await;
    assert_eq!(created.name, "Summer Photos");
    assert_eq!(created.description.as_deref(), Some("Beach snaps"));
    assert_eq!(created.visibility, "public");
    // Uploaders can open the collection they just created.
    let (status, _, _) = send(
        state,
        "GET",
        "/collections/summer-photos",
        Some(uploader.clone()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Curators may create private collections atomically.
    let (status, headers, body) = send(
        state,
        "POST",
        "/collections",
        Some(curator.clone()),
        Some(&form(&[
            ("name", "Private Photos"),
            ("slug", "private-photos"),
            ("description", "Only staff"),
            ("visibility", "private"),
        ])),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    assert_eq!(location(&headers), "/collections/private-photos");
    assert_eq!(
        get_collection(state, "private-photos").await.visibility,
        "private"
    );
    let (status, _, _) = send(
        state,
        "GET",
        "/collections/private-photos",
        Some(curator.clone()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = send(
        state,
        "GET",
        "/collections/private-photos",
        Some(uploader.clone()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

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

    let collection_id = collections::create(&state.pool, "photos", "Photos", None, None, "public")
        .await
        .expect("collection");
    let item_id = seed_item(state, "Owned item", Some(&owner_id)).await;

    // Anonymous callers are rejected by the handlers as well as by server middleware.
    let (status, _, body) = send(
        state,
        "POST",
        "/collections",
        None,
        Some(&form(&[
            ("name", "Anonymous"),
            ("slug", "anonymous"),
            ("visibility", "public"),
        ])),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        collections::get_by_slug(&state.pool, "anonymous")
            .await
            .expect("query")
            .is_none()
    );
    let (status, _, _) = send(
        state,
        "POST",
        &format!("/items/{item_id}/edit"),
        None,
        Some("title=Anon&description=x&tags=&collection="),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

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

    let photos_id = collections::create(&state.pool, "photos", "Photos", None, None, "public")
        .await
        .expect("photos");
    let docs_id = collections::create(&state.pool, "docs", "Documents", None, None, "public")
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
    assert!(html.contains(">year:1998</textarea>"), "{html}");
    assert!(html.contains("name=\"original_tags\""), "{html}");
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
        Some(&form(&[
            ("title", "Curated title"),
            ("description", ""),
            ("tags", "year:1999\nproject:alpha"),
            ("original_tags", "[\"year:1998\"]"),
            ("collection", "docs"),
        ])),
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

#[tokio::test]
async fn owner_saves_private_collection_and_comma_tag_without_losing_them() {
    let env = env().await;
    let state = &env.state;
    let owner_id = add_user(state, "owner", "uploader").await;
    let owner = principal(UserRole::Uploader, Some(&owner_id));
    let curator = principal(
        UserRole::Curator,
        Some(&add_user(state, "curator", "curator").await),
    );
    let private_id = collections::create(
        &state.pool,
        "private-notes",
        "Private notes",
        None,
        None,
        "private",
    )
    .await
    .expect("private collection");
    let item_id = seed_item(state, "Private item", Some(&owner_id)).await;
    collections::attach_item(&state.pool, &item_id, &private_id)
        .await
        .expect("attach");
    tags::tag_item(&state.pool, &item_id, "note:a,b")
        .await
        .expect("tag");

    let (status, _, html) = send(
        state,
        "GET",
        &format!("/items/{item_id}"),
        Some(owner.clone()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("name=\"original_tags\""), "{html}");
    assert!(html.contains("note:a,b"), "{html}");
    assert!(
        html.contains("<option value=\"private-notes\" selected>Private notes</option>"),
        "{html}"
    );

    // Owner saves title/description without changing tags or collection: the
    // private collection must not be re-resolved as a public caller.
    let (status, _, body) = send(
        state,
        "POST",
        &format!("/items/{item_id}/edit"),
        Some(owner.clone()),
        Some(&form(&[
            ("title", "Owner saved"),
            ("description", "Still private"),
            ("tags", "note:a,b"),
            ("original_tags", "[\"note:a,b\"]"),
            ("collection", "private-notes"),
        ])),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    let item = items::get(&state.pool, &item_id)
        .await
        .expect("item")
        .expect("row");
    assert_eq!(item.title, "Owner saved");
    assert_eq!(item.description.as_deref(), Some("Still private"));
    let current = tag_names(state, &item_id).await;
    assert_eq!(current, vec!["note:a,b".to_string()]);
    let memberships: Vec<String> = collections::for_item(&state.pool, &item_id)
        .await
        .expect("collections")
        .into_iter()
        .map(|collection| collection.id)
        .collect();
    assert_eq!(memberships, vec![private_id.clone()]);

    // An owner cannot change collection membership; check permission before
    // looking the target up so private collections are not disclosed.
    let (status, _, body) = send(
        state,
        "POST",
        &format!("/items/{item_id}/edit"),
        Some(owner),
        Some(&form(&[
            ("title", "Owner saved"),
            ("description", "Still private"),
            ("tags", "note:a,b"),
            ("original_tags", "[\"note:a,b\"]"),
            ("collection", "does-not-exist"),
        ])),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Changed tags containing a comma cannot be represented in the form.
    let (status, _, body) = send(
        state,
        "POST",
        &format!("/items/{item_id}/edit"),
        Some(curator.clone()),
        Some(&form(&[
            ("title", "Owner saved"),
            ("description", "Still private"),
            ("tags", "note:a,b\nnew:tag"),
            ("original_tags", "[\"note:a,b\"]"),
            ("collection", "private-notes"),
        ])),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("tags containing commas"), "{body}");
    assert_eq!(
        tag_names(state, &item_id).await,
        vec!["note:a,b".to_string()]
    );

    // Removing the comma tag and adding a valid one works.
    let (status, _, body) = send(
        state,
        "POST",
        &format!("/items/{item_id}/edit"),
        Some(curator.clone()),
        Some(&form(&[
            ("title", "Owner saved"),
            ("description", "Still private"),
            ("tags", "new:tag"),
            ("original_tags", "[\"note:a,b\"]"),
            ("collection", "private-notes"),
        ])),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    assert_eq!(
        tag_names(state, &item_id).await,
        vec!["new:tag".to_string()]
    );

    // Invalid added tag is rejected.
    let (status, _, body) = send(
        state,
        "POST",
        &format!("/items/{item_id}/edit"),
        Some(curator.clone()),
        Some(&form(&[
            ("title", "Owner saved"),
            ("description", "Still private"),
            ("tags", "ns:"),
            ("original_tags", "[\"new:tag\"]"),
            ("collection", "private-notes"),
        ])),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("invalid tag"), "{body}");
    assert_eq!(
        tag_names(state, &item_id).await,
        vec!["new:tag".to_string()]
    );

    // More than 32 added tags in one request is rejected.
    let many: Vec<String> = (0..33).map(|index| format!("k{index}:v")).collect();
    let many = many.join("\n");
    let (status, _, body) = send(
        state,
        "POST",
        &format!("/items/{item_id}/edit"),
        Some(curator.clone()),
        Some(&form(&[
            ("title", "Owner saved"),
            ("description", "Still private"),
            ("tags", &many),
            ("original_tags", "[\"new:tag\"]"),
            ("collection", "private-notes"),
        ])),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("at most 32 tags per request"), "{body}");
    assert_eq!(
        tag_names(state, &item_id).await,
        vec!["new:tag".to_string()]
    );

    // Only added tags are validated: a legacy tag already on the item stays
    // editable and does not block adding a valid tag.
    tags::tag_item(&state.pool, &item_id, "bad namespace:value")
        .await
        .expect("legacy tag");
    let current = tag_names(state, &item_id).await;
    let original = serde_json::to_string(&current).expect("json");
    let mut requested = current.join("\n");
    requested.push_str("\nextra:tag");
    let (status, _, body) = send(
        state,
        "POST",
        &format!("/items/{item_id}/edit"),
        Some(curator),
        Some(&form(&[
            ("title", "Owner saved"),
            ("description", "Still private"),
            ("tags", &requested),
            ("original_tags", &original),
            ("collection", "private-notes"),
        ])),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    let current = tag_names(state, &item_id).await;
    for expected in ["new:tag", "bad namespace:value", "extra:tag"] {
        assert!(current.iter().any(|tag| tag == expected), "{current:?}");
    }
}

async fn tag_names(state: &AppState, item_id: &str) -> Vec<String> {
    let mut names: Vec<String> = tags::for_item(&state.pool, item_id)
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
    names.sort();
    names
}
