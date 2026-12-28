//! Capture titles and thumbnails resolve archived resources without live HTTP.

use std::sync::Arc;
use std::time::Duration;

use localwayback_core::config::{Config, DatabaseConfig};
use localwayback_core::db;
use localwayback_core::domain::Origin;
use localwayback_core::jobs::{JobEnqueuer, JobQueue};
use localwayback_ia::CAPTURE_THUMB;
use localwayback_ia::capture_thumb::{
    capture_display_title, capture_thumb_url, maybe_enqueue_capture_thumb, process_capture_thumb,
};
use localwayback_ia::repo::{self, NewCapture};
use localwayback_ia::service::IaService;
use localwayback_ingest::{IngestRequest, IngestService};
use localwayback_preview::{Kind, PreviewConfig, PreviewService};
use localwayback_storage::StorageRouter;
use tempfile::TempDir;

struct Env {
    _dir: TempDir,
    pool: sqlx::AnyPool,
    router: Arc<StorageRouter>,
    ingest: Arc<IngestService>,
    previews: Arc<PreviewService>,
    queue: Arc<JobQueue>,
}

async fn env() -> Env {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config {
        database: DatabaseConfig {
            url: format!("sqlite://{}", dir.path().join("thumbs.db").display()),
            max_connections: 4,
        },
        ..Config::default()
    };
    config.storage.data_dir = dir.path().join("data");
    config.storage.tiers[0].root = Some(dir.path().join("hot"));
    config.validate().expect("config");
    std::fs::create_dir_all(&config.storage.data_dir).expect("data dir");
    let pool = db::connect(&config.database).await.expect("connect");
    db::migrate(&pool).await.expect("migrate");
    let queue = Arc::new(JobQueue::new(
        pool.clone(),
        "ia-thumb-test",
        Duration::from_secs(60),
    ));
    let router = Arc::new(
        StorageRouter::new(&config.storage, pool.clone(), Some(queue.clone()))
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
    Env {
        _dir: dir,
        pool,
        router,
        ingest,
        previews,
        queue,
    }
}

async fn ingest_bytes(env: &Env, filename: &str, mime: &str, bytes: &[u8]) -> (String, String) {
    let path = env._dir.path().join(filename);
    std::fs::write(&path, bytes).expect("write fixture");
    let request = IngestRequest {
        filename: filename.to_string(),
        claimed_mime: Some(mime.to_string()),
        title: Some(filename.to_string()),
        collection_id: None,
        tags: Vec::new(),
        origin: Origin::IaWayback.as_str().to_string(),
        source_type: "ia_wayback".to_string(),
        source_ref: Some(format!("test:{filename}")),
        source_path: None,
        placement_key: None,
        size_hint: Some(bytes.len() as u64),
        pinned: false,
        actor: "test".to_string(),
        provenance_json: None,
    };
    let outcome = env
        .ingest
        .ingest_path(&path, request)
        .await
        .expect("ingest");
    let _ = std::fs::remove_file(path);
    (outcome.item_id, outcome.blob_hash)
}

fn png_bytes(width: u32, height: u32) -> Vec<u8> {
    let image = image::RgbaImage::from_fn(width, height, |x, y| {
        image::Rgba([(x % 256) as u8, (y % 256) as u8, 120, 255])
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

async fn add_capture(
    env: &Env,
    timestamp: &str,
    url: &str,
    mime: &str,
    blob_hash: &str,
    size: u64,
) -> String {
    let mut capture = NewCapture::new(
        url.to_string(),
        timestamp.to_string(),
        "ia_cdx",
        "ia_wayback",
    );
    capture.status = Some(200);
    capture.mime = Some(mime.to_string());
    capture.digest = Some(format!("sha1:{timestamp}"));
    let (id, _) = repo::insert_capture(&env.pool, &capture)
        .await
        .expect("insert capture");
    repo::set_payload(&env.pool, &id, blob_hash, size, Some(mime))
        .await
        .expect("payload");
    id
}

#[tokio::test]
async fn html_capture_gets_title_and_archived_image_thumbnail() {
    let env = env().await;
    let image = png_bytes(640, 480);
    let (_, image_hash) = ingest_bytes(&env, "hero.png", "image/png", &image).await;
    let image_capture = add_capture(
        &env,
        "20000101000000",
        "http://example.com/images/hero.png",
        "image/png",
        &image_hash,
        image.len() as u64,
    )
    .await;

    let html = b"<!doctype html><html><head><title>Archived Hero &amp; Friends</title>\
        <meta property=\"og:image\" content=\"/images/hero.png\"></head>\
        <body><h1>Hello</h1></body></html>";
    let (_, html_hash) = ingest_bytes(&env, "page.html", "text/html", html).await;
    let page_capture = add_capture(
        &env,
        "20010101000000",
        "http://example.com/page.html",
        "text/html",
        &html_hash,
        html.len() as u64,
    )
    .await;

    let outcome = process_capture_thumb(&env.previews, &env.router, &env.pool, &page_capture)
        .await
        .expect("thumb job");
    assert_eq!(outcome.title.as_deref(), Some("Archived Hero & Friends"));
    assert!(outcome.updated);
    let thumb_hash = outcome.thumb_blob_hash.expect("thumb hash");
    assert!(
        env.previews
            .cached(&thumb_hash, Kind::ImageThumb256)
            .await
            .expect("cache")
            .is_some(),
        "image previewer must have cached a 256px thumbnail"
    );

    let row = repo::get(&env.pool, &page_capture)
        .await
        .expect("get")
        .expect("row");
    assert_eq!(row.title.as_deref(), Some("Archived Hero & Friends"));
    assert_eq!(row.thumb_blob_hash.as_deref(), Some(thumb_hash.as_str()));
    assert_eq!(
        capture_thumb_url(&row).as_deref(),
        Some(format!("/api/v1/captures/{page_capture}/thumb").as_str())
    );
    assert!(
        row.thumb_checked_at.is_some(),
        "tried capture must be marked checked"
    );
    let candidates = repo::list_thumb_candidates(&env.pool, None, 10)
        .await
        .expect("candidates");
    assert!(
        candidates
            .iter()
            .all(|candidate| candidate.id != page_capture),
        "tried capture must be skipped by backfill"
    );
    assert_eq!(capture_display_title(&row), "Archived Hero & Friends");

    // The resource capture itself remains untouched; the thumbnail was chosen
    // by URL lookup across the archive, not fetched live.
    let resource = repo::get(&env.pool, &image_capture)
        .await
        .expect("get resource")
        .expect("resource row");
    assert_eq!(resource.original_url, "http://example.com/images/hero.png");
    assert!(resource.thumb_blob_hash.is_none());
}

#[tokio::test]
async fn host_requeue_only_retries_pages_checked_before_image_and_does_not_churn() {
    let env = env().await;
    let html = b"<html><head><title>No image</title></head><body>plain</body></html>";
    let (_, hash) = ingest_bytes(&env, "page.html", "text/html", html).await;
    let older = add_capture(
        &env,
        "20010101000000",
        "http://example.com/older.html",
        "text/html",
        &hash,
        html.len() as u64,
    )
    .await;
    let newer = add_capture(
        &env,
        "20010201000000",
        "http://example.com/newer.html",
        "text/html",
        &hash,
        html.len() as u64,
    )
    .await;
    localwayback_core::db::query("UPDATE web_captures SET thumb_checked_at = ? WHERE id = ?")
        .bind(1_000_i64)
        .bind(&older)
        .execute(&env.pool)
        .await
        .expect("age older");
    localwayback_core::db::query("UPDATE web_captures SET thumb_checked_at = ? WHERE id = ?")
        .bind(5_000_i64)
        .bind(&newer)
        .execute(&env.pool)
        .await
        .expect("age newer");

    let prefix = localwayback_ia::host_url_key_prefix("http://example.com/hero.png").unwrap();
    let enqueuer = Some(env.queue.as_ref() as &dyn JobEnqueuer);
    let first = localwayback_ia::requeue_html_captures_for_host_prefix(
        &env.pool, enqueuer, &prefix, true, 3_000, 16,
    )
    .await
    .expect("requeue");
    assert_eq!(
        first, 1,
        "only the page checked before the image is retried"
    );
    let jobs = env.queue.list(20).await.expect("jobs");
    let queued_ids: Vec<String> = jobs
        .iter()
        .filter(|job| job.kind == CAPTURE_THUMB)
        .filter_map(|job| {
            serde_json::from_str::<serde_json::Value>(&job.payload_json)
                .ok()
                .and_then(|payload| payload["capture_id"].as_str().map(str::to_string))
        })
        .collect();
    assert_eq!(queued_ids, vec![older.clone()]);

    let second = localwayback_ia::requeue_html_captures_for_host_prefix(
        &env.pool, enqueuer, &prefix, true, 3_000, 16,
    )
    .await
    .expect("second requeue");
    assert_eq!(second, 0, "requeue must not churn the same page");
    assert_eq!(
        env.queue
            .list(20)
            .await
            .expect("jobs")
            .iter()
            .filter(|job| job.kind == CAPTURE_THUMB)
            .count(),
        1
    );
    let _ = newer;
}

#[tokio::test]
async fn capture_thumb_job_is_only_enqueued_for_html() {
    let env = env().await;
    maybe_enqueue_capture_thumb(
        Some(env.queue.as_ref() as &dyn JobEnqueuer),
        "cap-html",
        Some("text/html; charset=utf-8"),
        true,
    )
    .await;
    maybe_enqueue_capture_thumb(
        Some(env.queue.as_ref() as &dyn JobEnqueuer),
        "cap-image",
        Some("image/png"),
        true,
    )
    .await;
    maybe_enqueue_capture_thumb(
        Some(env.queue.as_ref() as &dyn JobEnqueuer),
        "cap-disabled",
        Some("text/html"),
        false,
    )
    .await;
    let jobs = env.queue.list(20).await.expect("jobs");
    let thumb_jobs: Vec<_> = jobs
        .iter()
        .filter(|job| job.kind == CAPTURE_THUMB)
        .collect();
    assert_eq!(thumb_jobs.len(), 1);
    let payload: serde_json::Value =
        serde_json::from_str(&thumb_jobs[0].payload_json).expect("payload");
    assert_eq!(payload["capture_id"], "cap-html");
}

#[tokio::test]
async fn backfill_skips_tried_rows_and_pages_by_cursor() {
    let env = env().await;
    let html = b"<html><head><title>No image</title></head><body>plain</body></html>";
    let (_, hash) = ingest_bytes(&env, "plain.html", "text/html", html).await;
    let first = add_capture(
        &env,
        "20010101000000",
        "http://example.com/a.html",
        "text/html",
        &hash,
        html.len() as u64,
    )
    .await;
    let second = add_capture(
        &env,
        "20010201000000",
        "http://example.com/b.html",
        "text/html",
        &hash,
        html.len() as u64,
    )
    .await;
    assert!(first < second, "ULID ordering should be stable");

    let report = localwayback_ia::backfill_capture_thumbs_page(
        &env.previews,
        &env.router,
        &env.pool,
        None,
        1,
    )
    .await
    .expect("page");
    assert_eq!(report.scanned, 1);
    assert_eq!(report.last_cursor.as_deref(), Some(first.as_str()));
    let checked = repo::get(&env.pool, &first)
        .await
        .expect("get")
        .expect("row");
    assert!(checked.thumb_checked_at.is_some());

    let next = localwayback_ia::backfill_capture_thumbs_page(
        &env.previews,
        &env.router,
        &env.pool,
        report.last_cursor.as_deref(),
        10,
    )
    .await
    .expect("next page");
    assert_eq!(next.scanned, 1);
    assert_eq!(next.last_cursor.as_deref(), Some(second.as_str()));

    let done = localwayback_ia::backfill_capture_thumbs_page(
        &env.previews,
        &env.router,
        &env.pool,
        None,
        10,
    )
    .await
    .expect("done");
    assert_eq!(done.scanned, 0);
}

#[tokio::test]
async fn warc_import_enqueues_capture_thumb_for_html_responses() {
    let env = env().await;
    let service = IaService::from_ingest(env.ingest.clone()).expect("service");
    service.set_previews_enabled(true);
    let body = "<html><head><title>From WARC</title></head><body>hi</body></html>";
    let content = format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n{body}");
    let record = format!(
        "WARC/1.0\r\nWARC-Type: response\r\nWARC-Target-URI: http://example.org/warc.html\r\n\
         WARC-Date: 2001-02-03T04:05:06Z\r\n\
         Content-Type: application/http; msgtype=response\r\n\
         Content-Length: {}\r\n\r\n{content}\r\n\r\n",
        content.len()
    );
    let path = env._dir.path().join("sample.warc");
    std::fs::write(&path, record).expect("warc");
    service
        .import_warc(&path, "sample.warc", None, &[])
        .await
        .expect("import");
    let jobs = env.queue.list(50).await.expect("jobs");
    let queued = jobs
        .iter()
        .find(|job| job.kind == CAPTURE_THUMB)
        .expect("capture_thumb job");
    let payload: serde_json::Value = serde_json::from_str(&queued.payload_json).expect("payload");
    let capture_id = payload["capture_id"].as_str().expect("capture id");
    let capture = repo::get(&env.pool, capture_id)
        .await
        .expect("get")
        .expect("capture");
    assert_eq!(capture.original_url, "http://example.org/warc.html");
}

#[tokio::test]
async fn recent_pages_are_newest_first_once_each_and_without_their_files() {
    let env = env().await;
    for (timestamp, url, mime) in [
        ("20020101000000", "http://example.com/c", "text/html"),
        ("20000101000000", "http://example.com/a", "text/html"),
        ("20010101000000", "http://example.com/b", "text/html"),
        ("20000601000000", "http://example.com/c", "text/html"),
        ("20050101000000", "http://example.com/logo.png", "image/png"),
    ] {
        let mut capture = NewCapture::new(url, timestamp, "ia_cdx", "ia_wayback");
        capture.mime = Some(mime.to_string());
        capture.payload_present = localwayback_core::db::DbBool(true);
        repo::insert_capture(&env.pool, &capture)
            .await
            .expect("insert");
    }
    let mut without_payload = NewCapture::new(
        "http://example.com/d",
        "20040101000000",
        "ia_cdx",
        "ia_wayback",
    );
    without_payload.mime = Some("text/html".to_string());
    without_payload.payload_present = localwayback_core::db::DbBool(false);
    repo::insert_capture(&env.pool, &without_payload)
        .await
        .expect("insert missing payload");
    let rows = repo::list_recent_pages(&env.pool, 10)
        .await
        .expect("newest");
    let timestamps: Vec<&str> = rows.iter().map(|row| row.timestamp_14.as_str()).collect();
    assert_eq!(
        timestamps,
        vec!["20020101000000", "20010101000000", "20000101000000"]
    );
}
