//! Public effect of an applied takedown: payload routes stop resolving and the
//! item page becomes a metadata-preserving tombstone.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use localwayback_app::AppState;
use localwayback_core::config::{Config, DatabaseConfig};
use localwayback_core::db;
use localwayback_core::jobs::JobQueue;
use localwayback_core::repos::blobs::{self, NewBlob};
use localwayback_core::repos::items::{self, NewItem};
use localwayback_core::repos::replicas;
use localwayback_ingest::IngestService;
use localwayback_server::{ServeSettings, build_app};
use localwayback_storage::StorageRouter;
use serde_json::Value;
use sha2::Digest;
use tempfile::TempDir;
use tower::ServiceExt;

struct Env {
    _dir: TempDir,
    pool: sqlx::SqlitePool,
    app: Router,
}

async fn env() -> Env {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config {
        database: DatabaseConfig {
            url: format!("sqlite://{}", dir.path().join("public.db").display()),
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
    db::ensure_instance_meta(&pool).await.expect("meta");
    let queue = Arc::new(JobQueue::new(
        pool.clone(),
        "public-test",
        Duration::from_secs(60),
    ));
    let router = Arc::new(
        StorageRouter::new(&config.storage, pool.clone(), Some(queue.clone()))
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
        Some(queue),
        None,
    );
    let app = build_app(state, &ServeSettings::from_config(&Default::default()));
    Env {
        _dir: dir,
        pool,
        app,
    }
}

async fn request(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, String) {
    let mut builder = Request::builder().method(method).uri(uri);
    let body = match body {
        Some(value) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let response = app
        .clone()
        .oneshot(builder.body(body).expect("request"))
        .await
        .expect("response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body");
    (status, String::from_utf8_lossy(&bytes).to_string())
}

async fn seed_item(pool: &sqlx::SqlitePool, data: &[u8], title: &str) -> String {
    let hash = blake3::hash(data).to_hex().to_string();
    let sha256 = hex::encode(sha2::Sha256::digest(data));
    let now = localwayback_core::ids::now_ms();
    blobs::upsert(
        pool,
        &NewBlob {
            blake3_hex: hash.clone(),
            sha256_hex: sha256,
            size_bytes: data.len() as u64,
            mime: Some("text/plain".to_string()),
            media_kind: "text".to_string(),
            format_id: None,
        },
        now,
    )
    .await
    .expect("blob");
    replicas::upsert_present(
        pool,
        &hash,
        "hot",
        &format!("blobs/test/{hash}"),
        data.len() as u64,
        now,
    )
    .await
    .expect("replica");
    let item = NewItem {
        primary_blob_hash: Some(hash),
        size_bytes: Some(data.len() as i64),
        media_kind: Some("text".to_string()),
        mime: Some("text/plain".to_string()),
        ..NewItem::new(title, "upload", "upload")
    };
    items::insert(pool, &item).await.expect("item")
}

#[tokio::test]
async fn applied_takedown_hides_payload_but_keeps_the_item_page() {
    let env = env().await;
    let item_id = seed_item(&env.pool, b"tombstone me", "notice.txt").await;

    let (status, body) = request(
        &env.app,
        "POST",
        "/api/v1/admin/takedowns",
        Some(serde_json::json!({
            "target_id": item_id,
            "requester": "rights holder",
            "reason": "request"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let created: Value = serde_json::from_str(&body).expect("json");
    let id = created["id"].as_str().expect("id").to_string();

    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/takedowns/{id}/apply"),
        Some(serde_json::json!({"notice": "Removed after review. Metadata retained."})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, _) = request(
        &env.app,
        "GET",
        &format!("/api/v1/items/{item_id}/raw"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = request(
        &env.app,
        "GET",
        &format!("/api/v1/items/{item_id}/download"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = request(&env.app, "GET", &format!("/api/v1/items/{item_id}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, page) = request(&env.app, "GET", &format!("/items/{item_id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page.contains("Takedown notice"), "{page}");
    assert!(
        page.contains("Removed after review. Metadata retained."),
        "{page}"
    );
    assert!(page.contains("notice.txt"), "metadata title remains");
    assert!(
        !page.contains(&format!("/api/v1/items/{item_id}/download")),
        "no download link on a tombstone"
    );
}
