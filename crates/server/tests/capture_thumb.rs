//! `/api/v1/captures/{id}/thumb` serves cached capture thumbnails.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use localwayback_app::AppState;
use localwayback_core::config::{Config, DatabaseConfig};
use localwayback_core::db;
use localwayback_ia::repo::{self, NewCapture};
use localwayback_ingest::IngestService;
use localwayback_preview::{BlobReader, PreviewConfig, PreviewRequest, PreviewService};
use localwayback_server::{ServeSettings, build_app};
use localwayback_storage::StorageRouter;
use tempfile::TempDir;
use tower::ServiceExt;

struct Env {
    _dir: TempDir,
    state: Arc<AppState>,
    previews: Arc<PreviewService>,
}

async fn env(auth_enabled: bool, public_read: bool) -> Env {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config {
        database: DatabaseConfig {
            url: format!("sqlite://{}", dir.path().join("captures.db").display()),
            max_connections: 4,
        },
        ..Config::default()
    };
    config.auth.enabled = auth_enabled;
    config.server.bind = "127.0.0.1:8420".to_string();
    config.server.base_url = "http://127.0.0.1:8420".to_string();
    config.server.public_read = public_read;
    config.storage.data_dir = dir.path().join("data");
    config.storage.tiers[0].root = Some(dir.path().join("hot"));
    config.validate().expect("config");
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
    let previews = Arc::new(
        PreviewService::new(PreviewConfig::new(dir.path().join("derived"))).expect("previews"),
    );
    let state = AppState::new(
        pool,
        router,
        ingest,
        Arc::new(config),
        dir.path().join("data"),
        auth_enabled,
        None,
        Some(previews.clone()),
    );
    Env {
        _dir: dir,
        state,
        previews,
    }
}

fn png_bytes() -> Vec<u8> {
    let image = image::RgbaImage::from_fn(200, 150, |x, y| {
        image::Rgba([(x % 256) as u8, (y % 256) as u8, 100, 255])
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

async fn capture_with_thumb(env: &Env) -> (String, String) {
    let mut capture = NewCapture::new(
        "http://example.com/page.html",
        "20010101000000",
        "ia_cdx",
        "ia_wayback",
    );
    capture.status = Some(200);
    capture.mime = Some("text/html".to_string());
    let (id, _) = repo::insert_capture(&env.state.pool, &capture)
        .await
        .expect("insert");
    let bytes = png_bytes();
    let hash = blake3::hash(&bytes).to_hex().to_string();
    env.previews
        .render(
            &PreviewRequest {
                blob_hash: &hash,
                mime: "image/png",
                media_kind: "image",
                filename: Some("hero.png"),
                size: bytes.len() as u64,
            },
            BlobReader::new(std::io::Cursor::new(bytes)),
        )
        .await
        .expect("render");
    repo::set_capture_thumbnail(&env.state.pool, &id, Some("Example page"), Some(&hash))
        .await
        .expect("thumb row");
    (id, hash)
}

async fn get(
    env: &Env,
    uri: &str,
    extra: &[(&str, &str)],
) -> (StatusCode, header::HeaderMap, Vec<u8>) {
    let app = build_app(
        env.state.clone(),
        &ServeSettings::from_config(&env.state.config.server),
    );
    let mut builder = Request::get(uri);
    for (name, value) in extra {
        builder = builder.header(*name, *value);
    }
    let response = app
        .oneshot(builder.body(Body::empty()).expect("request"))
        .await
        .expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body");
    (status, headers, bytes.to_vec())
}

#[tokio::test]
async fn capture_thumb_serves_cached_image_and_honours_etag() {
    let env = env(false, true).await;
    let (id, thumb_hash) = capture_with_thumb(&env).await;
    let uri = format!("/api/v1/captures/{id}/thumb");
    let (status, headers, bytes) = get(&env, &uri, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "image/png");
    assert_eq!(
        headers.get(header::CACHE_CONTROL).unwrap(),
        "public, max-age=86400"
    );
    assert_eq!(
        headers
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok()),
        Some(format!("\"{thumb_hash}\"").as_str())
    );
    let etag = headers
        .get(header::ETAG)
        .and_then(|value| value.to_str().ok())
        .expect("etag")
        .to_string();
    let (status, _, _) = get(&env, &uri, &[("if-none-match", etag.as_str())]).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);

    let (status, _, _) = get(&env, "/api/v1/captures/missing/thumb", &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let mut bare = NewCapture::new(
        "http://example.com/bare.html",
        "20010201000000",
        "ia_cdx",
        "ia_wayback",
    );
    bare.status = Some(200);
    bare.mime = Some("text/html".to_string());
    let (bare_id, _) = repo::insert_capture(&env.state.pool, &bare)
        .await
        .expect("insert bare");
    let (status, _, _) = get(&env, &format!("/api/v1/captures/{bare_id}/thumb"), &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn capture_thumb_respects_public_read() {
    let private = env(true, false).await;
    let (id, _) = capture_with_thumb(&private).await;
    let (status, _, _) = get(&private, &format!("/api/v1/captures/{id}/thumb"), &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let public = env(true, true).await;
    let (id, _) = capture_with_thumb(&public).await;
    let (status, _, _) = get(&public, &format!("/api/v1/captures/{id}/thumb"), &[]).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn capture_thumb_is_not_shared_cacheable_when_public_read_is_off() {
    let env = env(false, false).await;
    let (id, _) = capture_with_thumb(&env).await;
    let (status, headers, _) = get(&env, &format!("/api/v1/captures/{id}/thumb"), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CACHE_CONTROL).unwrap(),
        "private, no-store"
    );
}
