//! Home page dedupe and admin-only Storage link.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use localwayback_app::AppState;
use localwayback_auth::AuthPrincipal;
use localwayback_core::domain::UserRole;
use localwayback_ingest::IngestService;
use localwayback_testing::test_env;
use tower::ServiceExt;

async fn state() -> (tempfile::TempDir, Arc<AppState>) {
    let env = test_env().await;
    let ingest = IngestService::new(
        env.pool.clone(),
        env.router.clone(),
        &env.config.storage.data_dir,
        env.config.uploads.clone(),
    )
    .expect("ingest");
    let state = AppState::new(
        env.pool.clone(),
        env.router.clone(),
        ingest,
        Arc::new(env.config.clone()),
        env.config.storage.data_dir.clone(),
        false,
        None,
        None,
    );
    (env.dir, state)
}

async fn get_as(state: Arc<AppState>, principal: Option<AuthPrincipal>) -> (StatusCode, String) {
    let mut request = Request::builder().uri("/").body(Body::empty()).unwrap();
    if let Some(principal) = principal {
        request.extensions_mut().insert(principal);
    }
    let response = localwayback_ui::router(state)
        .oneshot(request)
        .await
        .expect("response");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    (status, String::from_utf8(bytes.to_vec()).expect("utf8"))
}

#[tokio::test]
async fn home_has_one_browse_by_origin_and_storage_link_is_admin_only() {
    let (_dir, state) = state().await;
    let (status, body) = get_as(state.clone(), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.matches("Browse by origin").count(), 1);
    assert!(
        body.contains("href=\"/admin\""),
        "single-operator admin sees Storage"
    );
    assert!(body.contains("Storage"));

    let viewer = AuthPrincipal {
        authenticated: true,
        user_id: Some("viewer-id".to_string()),
        name: "viewer".to_string(),
        role: UserRole::Viewer,
        scopes: None,
        via: localwayback_auth::AuthVia::Session,
        csrf: None,
        session_id: None,
    };
    let (status, body) = get_as(state, Some(viewer)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.matches("Browse by origin").count(), 1);
    assert!(
        !body.contains("href=\"/admin\""),
        "viewer must not link to admin"
    );
}
