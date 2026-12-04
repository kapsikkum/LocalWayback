//! Replay selection tests that need a real SQLite index.

use localwayback_core::config::{Config, DatabaseConfig};
use localwayback_core::db;
use localwayback_ia::replay;
use localwayback_ia::repo::{self, NewCapture};

async fn pool() -> sqlx::SqlitePool {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config {
        database: DatabaseConfig {
            url: format!("sqlite://{}", dir.path().join("replay.db").display()),
            max_connections: 2,
        },
        ..Config::default()
    };
    config.storage.data_dir = dir.path().join("data");
    config.storage.tiers[0].root = Some(dir.path().join("hot"));
    std::fs::create_dir_all(&config.storage.data_dir).expect("data");
    let pool = db::connect(&config.database).await.expect("connect");
    db::migrate(&pool).await.expect("migrate");
    std::mem::forget(dir);
    pool
}

async fn capture(pool: &sqlx::SqlitePool, timestamp: &str) {
    let mut capture = NewCapture::new(
        "http://example.com/page".to_string(),
        timestamp.to_string(),
        "ia_cdx",
        "ia_wayback",
    );
    capture.status = Some(200);
    capture.mime = Some("text/html".to_string());
    capture.digest = Some(format!("sha1:{timestamp}"));
    repo::insert_capture(pool, &capture).await.expect("insert");
}

#[tokio::test]
async fn nearest_prefers_at_or_before_then_falls_forward() {
    let pool = pool().await;
    for timestamp in ["20000101000000", "20020101000000", "20040101000000"] {
        capture(&pool, timestamp).await;
    }
    let keys = localwayback_ia::url_key_variants("http://example.com/page");

    let exact = repo::nearest(&pool, &keys, "20020101000000")
        .await
        .expect("query")
        .expect("capture");
    assert_eq!(exact.timestamp_14, "20020101000000");
    assert_eq!(
        replay::nearest_relation(&exact.timestamp_14, "20020101000000"),
        replay::NearestRelation::Exact
    );

    let before = repo::nearest(&pool, &keys, "20030101000000")
        .await
        .expect("query")
        .expect("capture");
    assert_eq!(before.timestamp_14, "20020101000000");
    assert_eq!(
        replay::nearest_relation(&before.timestamp_14, "20030101000000"),
        replay::NearestRelation::Before
    );

    let after = repo::nearest(&pool, &keys, "19990101000000")
        .await
        .expect("query")
        .expect("capture");
    assert_eq!(after.timestamp_14, "20000101000000");
    assert_eq!(
        replay::nearest_relation(&after.timestamp_14, "19990101000000"),
        replay::NearestRelation::After
    );
}

#[tokio::test]
async fn no_captures_returns_none() {
    let pool = pool().await;
    let keys = localwayback_ia::url_key_variants("http://example.com/missing");
    assert!(
        repo::nearest(&pool, &keys, "20000101000000")
            .await
            .expect("query")
            .is_none()
    );
}
