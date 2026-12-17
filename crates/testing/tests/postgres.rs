//! PostgreSQL conformance smoke test.
//!
//! Runs only when `LW_TEST_POSTGRES_URL` points at a disposable database.
//! Normal `cargo test` skips it so SQLite remains the zero-setup default.

use std::time::Duration;

use localwayback_core::access::Access;
use localwayback_core::config::{Config, DatabaseConfig};
use localwayback_core::db;
use localwayback_core::jobs::JobQueue;
use localwayback_core::repos::items::{self, NewItem};
use localwayback_core::repos::uploads::{self, NewUpload};
use localwayback_core::repos::users;
use localwayback_core::retention;
use localwayback_core::search::{self, SearchFilter};
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_migrations_search_jobs_and_retention() {
    let Ok(url) = std::env::var("LW_TEST_POSTGRES_URL") else {
        eprintln!("LW_TEST_POSTGRES_URL not set; skipping PostgreSQL smoke test");
        return;
    };

    let config = Config {
        database: DatabaseConfig {
            url,
            max_connections: 4,
        },
        auth: localwayback_core::config::AuthConfig {
            enabled: false,
            ..Default::default()
        },
        ..Config::default()
    };
    config.validate().expect("config");
    let pool = db::connect(&config.database).await.expect("connect");

    // A disposable test database: reset public so repeated runs start clean.
    db::query("DROP SCHEMA IF EXISTS public CASCADE")
        .execute(&pool)
        .await
        .expect("drop schema");
    db::query("CREATE SCHEMA public")
        .execute(&pool)
        .await
        .expect("create schema");
    db::migrate(&pool).await.expect("migrate");
    db::ensure_instance_meta(&pool).await.expect("meta");

    let item = NewItem {
        title: "Postgres scaling test".to_string(),
        description: Some("full text search and numeric booleans".to_string()),
        source_type: "test".to_string(),
        origin: "test".to_string(),
        visibility: "public".to_string(),
        pinned: false,
        ..NewItem::new("Postgres scaling test", "test", "test")
    };
    let id = items::insert(&pool, &item).await.expect("insert item");

    let page = search::search(
        &pool,
        "scaling",
        &SearchFilter::default(),
        10,
        0,
        Access::PUBLIC,
    )
    .await
    .expect("search");
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].id, id);
    assert!(!page.items[0].pinned.0);

    items::set_pinned(&pool, &id, true).await.expect("pin");
    let pinned = items::get(&pool, &id).await.expect("get").expect("item");
    assert!(pinned.pinned.0);

    let facets = search::facets(&pool, "scaling", Access::PUBLIC)
        .await
        .expect("facets");
    assert_eq!(facets.origins.len(), 1);

    let reindexed = search::reindex(&pool).await.expect("reindex");
    assert!(reindexed >= 1);
    let page = search::search(
        &pool,
        "scaling",
        &SearchFilter::default(),
        10,
        0,
        Access::PUBLIC,
    )
    .await
    .expect("search after reindex");
    assert_eq!(page.total, 1);

    let upload_user = users::create(&pool, "pg-uploader", None, "admin")
        .await
        .expect("upload user");
    let upload_id = localwayback_core::ids::new_id();
    uploads::create(
        &pool,
        &NewUpload {
            id: upload_id.clone(),
            user_id: Some(upload_user.clone()),
            filename: "quota.bin".to_string(),
            filename_raw: None,
            claimed_mime: None,
            size_hint: Some(100),
            chunk_size: 10,
            temp_path: "/tmp/quota.bin".to_string(),
            collection_id: None,
            tags_json: None,
            expires_at: localwayback_core::ids::now_ms() + 60_000,
        },
    )
    .await
    .expect("upload");
    assert!(
        uploads::advance_received(&pool, &upload_id, 0, 40)
            .await
            .expect("advance upload")
    );
    let quota =
        uploads::quota_bytes_for_user(&pool, &upload_user, localwayback_core::ids::now_ms(), None)
            .await
            .expect("quota");
    assert_eq!(quota, 100);

    let guard = db::try_scheduler_guard(&pool)
        .await
        .expect("scheduler guard")
        .expect("first scheduler leader");
    assert!(
        db::try_scheduler_guard(&pool)
            .await
            .expect("second scheduler guard")
            .is_none()
    );
    drop(guard);
    assert!(
        db::try_scheduler_guard(&pool)
            .await
            .expect("released scheduler guard")
            .is_some()
    );

    let queue_a = JobQueue::new(pool.clone(), "worker-a", Duration::from_secs(60));
    let queue_b = JobQueue::new(pool.clone(), "worker-b", Duration::from_secs(60));
    let (pg_first, pg_inserted) = queue_a
        .enqueue_deduped("pg_dedupe", &json!({"n": 1}), 0, "pg:dedupe:one")
        .await
        .expect("dedupe first");
    assert!(pg_inserted);
    let (pg_duplicate, pg_inserted_again) = queue_b
        .enqueue_deduped("pg_dedupe", &json!({"n": 2}), 0, "pg:dedupe:one")
        .await
        .expect("dedupe duplicate");
    assert_eq!(pg_duplicate, pg_first);
    assert!(!pg_inserted_again);
    let dedupe_index: i64 = db::query_scalar(
        "SELECT COUNT(*) FROM pg_indexes WHERE indexname = 'idx_jobs_dedupe_active'",
    )
    .fetch_one(&pool)
    .await
    .expect("index lookup");
    assert_eq!(dedupe_index, 1, "partial jobs dedupe index exists");

    let capture_id = localwayback_core::ids::new_id();
    let now = localwayback_core::ids::now_ms();
    db::query(
        "INSERT INTO web_captures
             (id, original_url, url_key, timestamp_14, source_type, origin,
              payload_present, title, created_at, updated_at)
         VALUES (?, 'http://pg.test/a', 'test,pg)/a', '20000101000000', 'test', 'test',
                 0, 'keep title', ?, ?)",
    )
    .bind(&capture_id)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("capture");
    db::query(
        "UPDATE web_captures
         SET title = COALESCE(?, title), thumb_blob_hash = COALESCE(?, thumb_blob_hash)
         WHERE id = ?",
    )
    .bind(Option::<String>::None)
    .bind(Option::<String>::None)
    .bind(&capture_id)
    .execute(&pool)
    .await
    .expect("coalesce null binds");
    let title: Option<String> = db::query_scalar("SELECT title FROM web_captures WHERE id = ?")
        .bind(&capture_id)
        .fetch_one(&pool)
        .await
        .expect("title");
    assert_eq!(title.as_deref(), Some("keep title"));

    let job_a = queue_a
        .enqueue("pg_test", &json!({"n": 1}), 0)
        .await
        .expect("enqueue a");
    let job_b = queue_a
        .enqueue("pg_test", &json!({"n": 2}), 0)
        .await
        .expect("enqueue b");
    let (first, second) = tokio::join!(queue_a.claim("pg_test", 2), queue_b.claim("pg_test", 2));
    let first = first.expect("claim a").expect("job a");
    let second = second.expect("claim b").expect("job b");
    assert_ne!(first.id, second.id);
    let mut ids = vec![first.id, second.id];
    ids.sort();
    let mut expected = vec![job_a, job_b];
    expected.sort();
    assert_eq!(ids, expected);
    queue_a.succeed(&ids[0]).await.expect("succeed a");
    queue_a.succeed(&ids[1]).await.expect("succeed b");

    for n in 0..3 {
        queue_a
            .enqueue("pg_limit", &json!({ "n": n }), 0)
            .await
            .expect("enqueue limit");
    }
    let queue_c = JobQueue::new(pool.clone(), "worker-c", Duration::from_secs(60));
    let (ra, rb, rc) = tokio::join!(
        queue_a.claim("pg_limit", 1),
        queue_b.claim("pg_limit", 1),
        queue_c.claim("pg_limit", 1)
    );
    let claimed = [ra, rb, rc]
        .into_iter()
        .filter_map(|result| result.expect("limit claim"))
        .count();
    assert_eq!(
        claimed, 1,
        "per-kind limit must hold under concurrent claims"
    );

    let old = localwayback_core::ids::now_ms() - 400 * 24 * 60 * 60 * 1000;
    db::query(
        "INSERT INTO audit_log (id, actor, action, target_type, target_id, created_at)
         VALUES (?, 'test', 'old.action', NULL, NULL, ?)",
    )
    .bind(localwayback_core::ids::new_id())
    .bind(old)
    .execute(&pool)
    .await
    .expect("audit");
    db::query(
        "INSERT INTO jobs
             (id, kind, payload_json, status, run_after, created_at, updated_at)
         VALUES ('old-job', 'test', '{}', 'succeeded', ?, ?, ?)",
    )
    .bind(old)
    .bind(old)
    .bind(old)
    .execute(&pool)
    .await
    .expect("old job");
    let report = retention::sweep(&pool, &config.retention, localwayback_core::ids::now_ms())
        .await
        .expect("retention");
    assert!(report.audit >= 1);
    assert!(report.jobs >= 1);
}
