//! Listing thumbnails, preview enqueue dedupe and the home capture strip.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use localwayback_app::AppState;
use localwayback_core::config::{Config, DatabaseConfig};
use localwayback_core::db;
use localwayback_core::jobs::JobQueue;
use localwayback_core::repos::{collections, tags};
use localwayback_ia::NewCapture;
use localwayback_ia::repo as ia_repo;
use localwayback_ingest::{IngestRequest, IngestService};
use localwayback_preview::{BlobReader, Kind, PreviewConfig, PreviewRequest, PreviewService};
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
            url: format!("sqlite://{}", dir.path().join("ui-thumbs.db").display()),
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
        "ui-thumbs-test",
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

async fn get(env: &Env, uri: &str) -> (StatusCode, String) {
    let router = localwayback_ui::routes::router().with_state(env.state.clone());
    let response = router
        .oneshot(Request::get(uri).body(Body::empty()).expect("request"))
        .await
        .expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body");
    (status, String::from_utf8_lossy(&bytes).to_string())
}

fn png_bytes(width: u32, height: u32) -> Vec<u8> {
    let image = image::RgbaImage::from_fn(width, height, |x, y| {
        image::Rgba([(x % 256) as u8, (y % 256) as u8, 160, 255])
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

async fn ingest_item(env: &Env, filename: &str, title: &str, bytes: &[u8]) -> (String, String) {
    let outcome = env
        .state
        .ingest
        .ingest_stream(
            Box::pin(std::io::Cursor::new(bytes.to_vec())),
            IngestRequest {
                filename: filename.to_string(),
                claimed_mime: Some("image/png".to_string()),
                title: Some(title.to_string()),
                size_hint: Some(bytes.len() as u64),
                ..IngestRequest::new(filename)
            },
        )
        .await
        .expect("ingest");
    (outcome.item_id, outcome.blob_hash)
}

async fn render_thumbs(env: &Env, blob_hash: &str, filename: &str, bytes: &[u8]) {
    env.previews
        .render(
            &PreviewRequest {
                blob_hash,
                mime: "image/png",
                media_kind: "image",
                filename: Some(filename),
                size: bytes.len() as u64,
            },
            BlobReader::new(std::io::Cursor::new(bytes.to_vec())),
        )
        .await
        .expect("render");
}

#[tokio::test]
async fn listing_handlers_render_cached_thumbnails_and_enqueue_missing_once() {
    let env = env().await;
    let with_thumb = png_bytes(320, 240);
    let (thumbed_id, thumbed_hash) =
        ingest_item(&env, "thumbed.png", "Needle with thumb", &with_thumb).await;
    render_thumbs(&env, &thumbed_hash, "thumbed.png", &with_thumb).await;

    let missing = png_bytes(300, 200);
    let (missing_id, _) = ingest_item(&env, "missing.png", "Needle without thumb", &missing).await;

    let collection = collections::create(&env.state.pool, "album", "Album", None, None, "public")
        .await
        .expect("collection");
    collections::attach_item(&env.state.pool, &thumbed_id, &collection)
        .await
        .expect("attach");
    let tag = tags::ensure(&env.state.pool, "topic", "needle")
        .await
        .expect("tag");
    tags::attach_item(&env.state.pool, &thumbed_id, &tag)
        .await
        .expect("tag item");
    localwayback_core::search::refresh_item(&env.state.pool, &thumbed_id)
        .await
        .expect("fts thumbed");
    localwayback_core::search::refresh_item(&env.state.pool, &missing_id)
        .await
        .expect("fts missing");

    let thumb_src = format!("/api/v1/items/{thumbed_id}/preview/thumb256");
    let img_tag = format!("<img class=\"thumb\" src=\"{thumb_src}\"");

    let (status, home) = get(&env, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(home.contains(&img_tag), "home item thumb missing: {home}");
    assert!(home.contains("Needle with thumb"));
    assert!(home.contains("Needle without thumb"));

    let (status, search) = get(&env, "/search?q=Needle").await;
    assert_eq!(status, StatusCode::OK);
    assert!(search.contains(&img_tag), "search thumb missing: {search}");

    let (status, collection_page) = get(&env, "/collections/album").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        collection_page.contains(&img_tag),
        "collection thumb missing: {collection_page}"
    );

    let (status, tag_page) = get(&env, "/tags/topic:needle").await;
    assert_eq!(status, StatusCode::OK);
    assert!(tag_page.contains(&img_tag), "tag thumb missing: {tag_page}");

    let preview_jobs = |jobs: &[localwayback_core::jobs::JobRecord]| {
        jobs.iter()
            .filter(|job| job.kind == "preview_render")
            .filter_map(|job| {
                let payload: serde_json::Value =
                    serde_json::from_str(&job.payload_json).expect("payload");
                payload["item_id"].as_str().map(str::to_string)
            })
            .collect::<Vec<_>>()
    };
    let first_jobs = preview_jobs(&env.queue.list(50).await.expect("jobs"));
    assert!(
        first_jobs.contains(&missing_id),
        "missing thumb was not queued"
    );
    assert!(
        !first_jobs.contains(&thumbed_id),
        "cached thumb must not queue a render"
    );
    let missing_jobs = first_jobs.iter().filter(|id| *id == &missing_id).count();
    assert_eq!(missing_jobs, 1, "render must be deduped");

    let (status, _) = get(&env, "/").await;
    assert_eq!(status, StatusCode::OK);
    let second_jobs = preview_jobs(&env.queue.list(50).await.expect("jobs"));
    assert_eq!(
        second_jobs.iter().filter(|id| *id == &missing_id).count(),
        1,
        "second load must reuse the pending render"
    );
}

#[tokio::test]
async fn home_shows_recent_captures_newest_first_with_thumbnails() {
    let env = env().await;
    let mut older = NewCapture::new(
        "http://example.com/old",
        "20000101000000",
        "ia_cdx",
        "ia_wayback",
    );
    older.status = Some(200);
    older.mime = Some("text/html".to_string());
    older.payload_present = localwayback_core::db::DbBool(true);
    let (older_id, _) = ia_repo::insert_capture(&env.state.pool, &older)
        .await
        .expect("older");
    ia_repo::set_capture_thumbnail(&env.state.pool, &older_id, Some("Older capture"), None)
        .await
        .expect("older title");

    let mut newer = NewCapture::new(
        "http://example.com/new",
        "20030101000000",
        "ia_cdx",
        "ia_wayback",
    );
    newer.status = Some(200);
    newer.mime = Some("text/html".to_string());
    newer.payload_present = localwayback_core::db::DbBool(true);
    let (newer_id, _) = ia_repo::insert_capture(&env.state.pool, &newer)
        .await
        .expect("newer");
    let hash = "a".repeat(64);
    ia_repo::set_capture_thumbnail(
        &env.state.pool,
        &newer_id,
        Some("Newest capture"),
        Some(&hash),
    )
    .await
    .expect("newer thumb");

    let (status, home) = get(&env, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        home.contains("Recently saved pages"),
        "capture strip missing"
    );
    assert!(home.contains("Newest capture"));
    assert!(home.contains("Older capture"));
    assert!(
        home.contains(&format!("/api/v1/captures/{newer_id}/thumb")),
        "capture thumb URL missing: {home}"
    );
    assert!(
        home.contains("/web/20030101000000/http://example.com/new"),
        "capture strip must link to replay: {home}"
    );
    let newer_pos = home.find("Newest capture").expect("newer");
    let older_pos = home.find("Older capture").expect("older");
    assert!(newer_pos < older_pos, "captures must be newest first");
}

#[tokio::test]
async fn listing_caps_new_preview_enqueues_at_eight() {
    let env = env().await;
    for index in 0..10u32 {
        let bytes = png_bytes(100 + index, 80 + index);
        let (id, _) = ingest_item(
            &env,
            &format!("cap-{index}.png"),
            &format!("CapNeedle {index}"),
            &bytes,
        )
        .await;
        localwayback_core::search::refresh_item(&env.state.pool, &id)
            .await
            .expect("fts");
    }
    let (status, _) = get(&env, "/search?q=CapNeedle").await;
    assert_eq!(status, StatusCode::OK);
    let jobs = env.queue.list(50).await.expect("jobs");
    let preview_jobs = jobs
        .iter()
        .filter(|job| job.kind == "preview_render")
        .count();
    assert_eq!(preview_jobs, 8, "one listing render enqueues at most eight");
}

#[tokio::test]
async fn failed_preview_is_not_reenqueued_on_reload() {
    let env = env().await;
    let bytes = png_bytes(180, 120);
    let (item_id, hash) = ingest_item(&env, "bad.png", "Bad image", &bytes).await;
    env.previews.mark_failed(&hash, Kind::ImageThumb256).await;

    let (status, _) = get(&env, "/").await;
    assert_eq!(status, StatusCode::OK);
    let jobs = env.queue.list(50).await.expect("jobs");
    let queued = jobs.iter().any(|job| {
        if job.kind != "preview_render" {
            return false;
        }
        let payload: serde_json::Value = serde_json::from_str(&job.payload_json).expect("payload");
        payload["item_id"].as_str() == Some(item_id.as_str())
    });
    assert!(!queued, "negative-cached failure must not re-enqueue");
}
