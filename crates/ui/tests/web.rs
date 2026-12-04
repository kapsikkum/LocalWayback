//! The Wayback screens read the real `web_captures` table.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use localwayback_app::AppState;
use localwayback_core::config::{Config, DatabaseConfig};
use localwayback_core::db;
use localwayback_ia::repo::{self, NewCapture};
use localwayback_ingest::IngestService;
use localwayback_storage::StorageRouter;
use localwayback_ui::content;
use tower::ServiceExt;

async fn state() -> Arc<AppState> {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config {
        database: DatabaseConfig {
            url: format!("sqlite://{}", dir.path().join("web.db").display()),
            max_connections: 2,
        },
        ..Config::default()
    };
    config.storage.data_dir = dir.path().join("data");
    config.storage.tiers[0].root = Some(dir.path().join("hot"));
    std::fs::create_dir_all(&config.storage.data_dir).expect("data");
    let pool = db::connect(&config.database).await.expect("connect");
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
    let state = AppState::new(
        pool,
        router,
        ingest,
        Arc::new(config),
        dir.path().join("data"),
        false,
        None,
        None,
    );
    // Keep the temp dir alive for the process; the SQLite handles stay valid.
    std::mem::forget(dir);
    state
}

async fn body(router: axum::Router, uri: &str) -> (StatusCode, String) {
    let response = router
        .oneshot(Request::get(uri).body(Body::empty()).expect("request"))
        .await
        .expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 2 * 1024 * 1024)
        .await
        .expect("body");
    (status, String::from_utf8_lossy(&bytes).to_string())
}

#[tokio::test]
async fn web_screens_read_real_captures() {
    let state = state().await;
    for (timestamp, payload) in [
        ("20000101000000", true),
        ("20010101000000", true),
        ("20020101000000", false),
    ] {
        let mut capture = NewCapture::new(
            "http://example.com/page".to_string(),
            timestamp.to_string(),
            "ia_cdx",
            "ia_wayback",
        );
        capture.status = Some(200);
        capture.mime = Some("text/html".to_string());
        capture.digest = Some(format!("sha1:{timestamp}"));
        capture.payload_present = payload;
        repo::insert_capture(&state.pool, &capture)
            .await
            .expect("insert");
    }

    let router = content::router_with_state(state.clone());
    let (status, html) = body(router.clone(), "/web?url=http%3A%2F%2Fexample.com%2Fpage").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("3 total"), "timeline count missing: {html}");
    assert!(html.contains("2000-01-01 00:00:00"), "capture rows missing");
    assert!(html.contains("Nearest capture"), "nearest panel missing");
    assert!(html.contains("2002-01-01 00:00:00"));

    let (status, html) = body(router.clone(), "/web/timemap/example.com%2Fpage").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("3 capture(s)"), "timemap count missing");

    let (status, html) = body(router, "/web/20020101000000/http://example.com/page").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains("Replay is not implemented yet"),
        "the replay route must stay an honest placeholder"
    );
}
