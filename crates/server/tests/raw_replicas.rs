//! Raw and download responses never promise bytes no replica can serve.

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use localwayback_app::AppState;
use localwayback_core::config::{Config, DatabaseConfig, TierConfig};
use localwayback_core::db;
use localwayback_core::repos::blobs::{self, NewBlob};
use localwayback_core::repos::items::{self, NewItem};
use localwayback_core::repos::replicas;
use localwayback_ingest::IngestService;
use localwayback_server::{ServeSettings, build_app};
use localwayback_storage::StorageRouter;
use sha2::Digest;
use tempfile::TempDir;
use tower::ServiceExt;

const PAYLOAD: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";

struct Env {
    _dir: TempDir,
    pool: sqlx::SqlitePool,
    app: Router,
    hot: PathBuf,
    warm: PathBuf,
}

async fn env() -> Env {
    let dir = tempfile::tempdir().expect("tempdir");
    let hot = dir.path().join("hot");
    let warm = dir.path().join("warm");
    let mut config = Config {
        database: DatabaseConfig {
            url: format!("sqlite://{}", dir.path().join("raw.db").display()),
            max_connections: 4,
        },
        ..Config::default()
    };
    config.storage.data_dir = dir.path().join("data");
    config.storage.tiers[0].root = Some(hot.clone());
    config.storage.tiers.push(TierConfig {
        name: "warm".to_string(),
        backend: "local".to_string(),
        role: "warm".to_string(),
        priority: 20,
        root: Some(warm.clone()),
        ..TierConfig::default()
    });
    config.validate().expect("config");
    std::fs::create_dir_all(&config.storage.data_dir).expect("data dir");

    let pool = db::connect(&config.database).await.expect("connect");
    db::migrate(&pool).await.expect("migrate");
    let router = Arc::new(
        StorageRouter::new(&config.storage, pool.clone(), None)
            .await
            .expect("router"),
    );
    let data_dir = config.storage.data_dir.clone();
    let ingest = IngestService::new(
        pool.clone(),
        router.clone(),
        &data_dir,
        config.uploads.clone(),
    )
    .expect("ingest");
    let state = AppState::new(
        pool.clone(),
        router,
        ingest,
        Arc::new(config),
        data_dir,
        false,
        None,
        None,
    );
    let app = build_app(state, &ServeSettings::from_config(&Default::default()));
    Env {
        _dir: dir,
        pool,
        app,
        hot,
        warm,
    }
}

/// An item whose blob has a `present` replica row on each named tier. Files are
/// written only where `files` says so, which is how a replica goes missing.
async fn seed(env: &Env, tiers: &[&str], files: &[(&str, &[u8])]) -> String {
    let hash = blake3::hash(PAYLOAD).to_hex().to_string();
    let now = localwayback_core::ids::now_ms();
    blobs::upsert(
        &env.pool,
        &NewBlob {
            blake3_hex: hash.clone(),
            sha256_hex: hex::encode(sha2::Sha256::digest(PAYLOAD)),
            size_bytes: PAYLOAD.len() as u64,
            mime: Some("text/plain".to_string()),
            media_kind: "text".to_string(),
            format_id: None,
        },
        now,
    )
    .await
    .expect("blob");
    let key = format!("blobs/test/{hash}");
    for tier in tiers {
        replicas::upsert_present(&env.pool, &hash, tier, &key, PAYLOAD.len() as u64, now)
            .await
            .expect("replica");
    }
    for (tier, bytes) in files {
        let root = if *tier == "hot" { &env.hot } else { &env.warm };
        let path = root.join(&key);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(path, bytes).expect("replica file");
    }
    let item = NewItem {
        primary_blob_hash: Some(hash),
        size_bytes: Some(PAYLOAD.len() as i64),
        media_kind: Some("text".to_string()),
        mime: Some("text/plain".to_string()),
        ..NewItem::new("payload.txt", "upload", "upload")
    };
    items::insert(&env.pool, &item).await.expect("item")
}

async fn send(
    env: &Env,
    method: &str,
    uri: &str,
    range: Option<&str>,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(range) = range {
        builder = builder.header(header::RANGE, range);
    }
    let response = env
        .app
        .clone()
        .oneshot(builder.body(Body::empty()).expect("request"))
        .await
        .expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .map(|bytes| bytes.to_vec())
        .unwrap_or_default();
    (status, headers, bytes)
}

#[tokio::test]
async fn single_replica_with_a_missing_file_is_410_before_any_length_is_sent() {
    let env = env().await;
    let item = seed(&env, &["hot"], &[]).await;
    for endpoint in ["raw", "download"] {
        let uri = format!("/api/v1/items/{item}/{endpoint}");
        let (status, headers, body) = send(&env, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::GONE, "{endpoint}");
        assert!(
            headers.get(header::CONTENT_LENGTH).is_none_or(|length| {
                length
                    .to_str()
                    .ok()
                    .and_then(|text| text.parse::<usize>().ok())
                    == Some(body.len())
            }),
            "an error body must not advertise the payload length"
        );
        assert!(
            !String::from_utf8_lossy(&body).contains("0123456789"),
            "no payload bytes"
        );
        assert!(headers.get(header::CONTENT_DISPOSITION).is_none());
        assert!(headers.get("x-lw-sha256").is_none());

        let (status, _, _) = send(&env, "HEAD", &uri, None).await;
        assert_eq!(
            status,
            StatusCode::GONE,
            "HEAD {endpoint} must not promise a length"
        );
    }
}

#[tokio::test]
async fn all_replicas_missing_is_410_and_stays_410_on_the_next_request() {
    let env = env().await;
    let item = seed(&env, &["hot", "warm"], &[]).await;
    let uri = format!("/api/v1/items/{item}/raw");
    let (status, _, _) = send(&env, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::GONE);
    // The first request marked both replicas corrupt; the answer must not
    // silently turn into a different status.
    let (status, _, _) = send(&env, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::GONE);
    let (status, _, _) = send(&env, "GET", &uri, Some("bytes=2-5")).await;
    assert_eq!(status, StatusCode::GONE);
}

#[tokio::test]
async fn a_missing_replica_falls_back_to_the_next_one() {
    let env = env().await;
    let item = seed(&env, &["hot", "warm"], &[("warm", PAYLOAD)]).await;
    let uri = format!("/api/v1/items/{item}/raw");

    let (status, headers, body) = send(&env, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, PAYLOAD);
    assert_eq!(
        headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        Some(PAYLOAD.len().to_string().as_str())
    );

    let hash = blake3::hash(PAYLOAD).to_hex().to_string();
    let hot = replicas::get(&env.pool, &hash, "hot")
        .await
        .expect("query")
        .expect("hot row");
    assert_eq!(hot.state, "corrupt", "the missing replica is flagged");

    let (status, _, body) = send(&env, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, PAYLOAD);
    let (status, _, _) = send(&env, "HEAD", &uri, None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_truncated_replica_is_skipped_for_a_complete_one() {
    let env = env().await;
    let item = seed(
        &env,
        &["hot", "warm"],
        &[("hot", &PAYLOAD[..10]), ("warm", PAYLOAD)],
    )
    .await;
    let (status, headers, body) = send(
        &env,
        "GET",
        &format!("/api/v1/items/{item}/download"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, PAYLOAD, "the short copy must never be served");
    assert_eq!(
        headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        Some(PAYLOAD.len().to_string().as_str())
    );
}

#[tokio::test]
async fn range_requests_still_work_with_and_without_a_fallback() {
    let env = env().await;
    let item = seed(&env, &["hot", "warm"], &[("warm", PAYLOAD)]).await;
    let uri = format!("/api/v1/items/{item}/raw");

    let (status, headers, body) = send(&env, "GET", &uri, Some("bytes=5-9")).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, &PAYLOAD[5..10]);
    assert_eq!(
        headers
            .get(header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok()),
        Some(format!("bytes 5-9/{}", PAYLOAD.len()).as_str())
    );
    assert_eq!(
        headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        Some("5")
    );

    let (status, _, body) = send(&env, "GET", &uri, Some("bytes=-4")).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, &PAYLOAD[PAYLOAD.len() - 4..]);

    let (status, headers, _) = send(&env, "GET", &uri, Some("bytes=999-")).await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert!(headers.get(header::CONTENT_RANGE).is_some());
}

#[tokio::test]
async fn a_healthy_single_replica_streams_whole_and_by_range() {
    let env = env().await;
    let item = seed(&env, &["hot"], &[("hot", PAYLOAD)]).await;
    let uri = format!("/api/v1/items/{item}/raw");
    let (status, _, body) = send(&env, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, PAYLOAD);
    let (status, _, body) = send(&env, "GET", &uri, Some("bytes=0-2")).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, &PAYLOAD[..3]);
    let (status, headers, _) = send(&env, "HEAD", &uri, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        Some(PAYLOAD.len().to_string().as_str())
    );
}
