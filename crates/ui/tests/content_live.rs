//! Live content routes read real rows, not fixtures.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use localwayback_app::AppState;
use localwayback_core::config::{Config, TierConfig};
use localwayback_core::db;
use localwayback_git::model::ParsedThread;
use localwayback_git::store;
use localwayback_ingest::IngestService;
use localwayback_storage::StorageRouter;
use tower::ServiceExt;

async fn app() -> (tempfile::TempDir, Arc<AppState>) {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config::default();
    config.database.url = format!("sqlite://{}", dir.path().join("db.sqlite").display());
    config.database.max_connections = 2;
    config.storage.data_dir = dir.path().join("data");
    config.storage.tiers = vec![TierConfig {
        name: "hot".into(),
        backend: "local".into(),
        role: "hot".into(),
        priority: 10,
        root: Some(dir.path().join("hot")),
        ..TierConfig::default()
    }];
    std::fs::create_dir_all(&config.storage.data_dir).expect("data");
    let pool = db::connect(&config.database).await.expect("db");
    db::migrate(&pool).await.expect("migrate");
    let router = Arc::new(
        StorageRouter::new(&config.storage, pool.clone(), None)
            .await
            .expect("router"),
    );
    let ingest = IngestService::new(
        pool.clone(),
        router.clone(),
        &config.storage.data_dir,
        config.uploads.clone(),
    )
    .expect("ingest");
    let source = store::create_source(&pool, "github", Some("https://github.com"))
        .await
        .expect("source");
    let repo_id = store::create_repo(
        &pool,
        &source,
        "acme",
        "widgets",
        "https://github.com/acme/widgets",
        "git/test.git",
    )
    .await
    .expect("repo");
    let parsed = ParsedThread {
        number: 7,
        external_id: Some("1007".into()),
        kind: "issue".into(),
        title: "Live row, not a fixture".into(),
        body: Some("Archived body.".into()),
        state: Some("open".into()),
        author: Some("archivist".into()),
        labels: vec!["bug".into()],
        milestone: None,
        created_at: Some(1_790_848_800_000),
        updated_at: Some(1_790_848_800_000),
        closed_at: None,
        comment_count: 0,
        raw: serde_json::json!({ "number": 7 }),
    };
    let (thread_id, _) = store::upsert_thread(
        &pool,
        &repo_id,
        &parsed,
        parsed.body.as_deref(),
        1_790_848_800_000,
    )
    .await
    .expect("thread");
    store::upsert_event(
        &pool,
        &thread_id,
        "body",
        "body",
        Some("archivist"),
        Some("Archived body."),
        None,
        parsed.created_at,
        1_790_848_800_000,
        0,
    )
    .await
    .expect("event");

    let data_dir = config.storage.data_dir.clone();
    let state = AppState::new(
        pool,
        router,
        ingest,
        Arc::new(config),
        data_dir,
        false,
        None,
        None,
    );
    (dir, state)
}

async fn get(state: Arc<AppState>, path: &str) -> (StatusCode, String) {
    let res = localwayback_ui::content::router_with_state(state)
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

#[tokio::test]
async fn live_git_routes_render_database_rows() {
    let (_dir, state) = app().await;
    let (status, html) = get(state.clone(), "/git/github/acme/widgets").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Live row, not a fixture"));
    assert!(!html.contains("zinepress"));

    let (status, html) = get(state.clone(), "/git/github/acme/widgets/issues/7").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Archived body."));
    assert!(html.contains("archivist"));

    let (status, html) = get(state.clone(), "/git/github/acme/widgets/releases").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Not implemented yet"));
}

#[tokio::test]
async fn live_git_routes_404_for_unknown_rows() {
    let (_dir, state) = app().await;
    let (status, _) = get(state.clone(), "/git/github/acme/missing").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = get(state, "/git/github/acme/widgets/issues/999").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
