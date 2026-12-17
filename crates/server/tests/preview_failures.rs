//! Preview API enqueue dedupe and negative-cache responses.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use localwayback_app::AppState;
use localwayback_core::config::{Config, DatabaseConfig};
use localwayback_core::db;
use localwayback_core::jobs::JobQueue;
use localwayback_ingest::{IngestRequest, IngestService};
use localwayback_preview::{Kind, PreviewConfig, PreviewService};
use localwayback_server::{ServeSettings, build_app};
use localwayback_storage::StorageRouter;
use tempfile::TempDir;
use tower::ServiceExt;

struct Env {
    _dir: TempDir,
    state: Arc<AppState>,
    previews: Arc<PreviewService>,
    queue: Arc<JobQueue>,
}

async fn env() -> Env {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config {
        database: DatabaseConfig {
            url: format!("sqlite://{}", dir.path().join("preview-api.db").display()),
            max_connections: 4,
        },
        ..Config::default()
    };
    config.storage.data_dir = dir.path().join("data");
    config.storage.tiers[0].root = Some(dir.path().join("hot"));
    config.validate().expect("config");
    std::fs::create_dir_all(&config.storage.data_dir).expect("data");
    let pool = db::connect(&config.database).await.expect("connect");
    db::migrate(&pool).await.expect("migrate");
    let queue = Arc::new(JobQueue::new(
        pool.clone(),
        "preview-api-test",
        Duration::from_secs(60),
    ));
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
    let previews = Arc::new(
        PreviewService::new(PreviewConfig::new(dir.path().join("derived"))).expect("previews"),
    );
    let state = AppState::new(
        pool,
        router,
        ingest,
        Arc::new(config),
        dir.path().join("data"),
        false,
        Some(queue.clone()),
        Some(previews.clone()),
    );
    Env {
        _dir: dir,
        state,
        previews,
        queue,
    }
}

fn png_bytes() -> Vec<u8> {
    let image = image::RgbaImage::from_fn(180, 120, |x, y| {
        image::Rgba([(x % 256) as u8, (y % 256) as u8, 90, 255])
    });
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgba8(image)
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .expect("png");
    bytes
}

async fn ingest_image(env: &Env) -> (String, String) {
    let bytes = png_bytes();
    let outcome = env
        .state
        .ingest
        .ingest_stream(
            Box::pin(std::io::Cursor::new(bytes.clone())),
            IngestRequest {
                claimed_mime: Some("image/png".to_string()),
                title: Some("Preview queue image".to_string()),
                size_hint: Some(bytes.len() as u64),
                ..IngestRequest::new("preview.png")
            },
        )
        .await
        .expect("ingest");
    (outcome.item_id, outcome.blob_hash)
}

async fn get(env: &Env, uri: &str) -> StatusCode {
    let app = build_app(
        env.state.clone(),
        &ServeSettings::from_config(&env.state.config.server),
    );
    let response = app
        .oneshot(Request::get(uri).body(Body::empty()).expect("request"))
        .await
        .expect("response");
    response.status()
}

#[tokio::test]
async fn preview_api_dedupes_pending_enqueue_and_404s_negative_cache() {
    let env = env().await;
    let (item_id, blob_hash) = ingest_image(&env).await;
    let uri = format!("/api/v1/items/{item_id}/preview/thumb256");

    assert_eq!(get(&env, &uri).await, StatusCode::ACCEPTED);
    assert_eq!(get(&env, &uri).await, StatusCode::ACCEPTED);
    let jobs = env.queue.list(20).await.expect("jobs");
    let preview_jobs: Vec<_> = jobs
        .iter()
        .filter(|job| job.kind == "preview_render")
        .collect();
    assert_eq!(preview_jobs.len(), 1, "enqueue must be deduped");
    assert_eq!(
        preview_jobs[0].dedupe_key.as_deref(),
        Some(format!("listing_thumb:{item_id}:thumb256").as_str())
    );

    env.previews
        .mark_failed(&blob_hash, Kind::ImageThumb256)
        .await;
    assert_eq!(get(&env, &uri).await, StatusCode::NOT_FOUND);
    assert_eq!(
        env.queue
            .list(20)
            .await
            .expect("jobs")
            .iter()
            .filter(|job| job.kind == "preview_render")
            .count(),
        1,
        "failed preview must not enqueue another render"
    );
}
