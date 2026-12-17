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
    db::query("DELETE FROM web_captures WHERE id = ?")
        .bind(&capture_id)
        .execute(&pool)
        .await
        .expect("cleanup capture");
    let payload = json!({"upload_id": upload_id});
    let (enqueue_a, enqueue_b) = tokio::join!(
        queue_a.enqueue_unique_upload_job(&upload_id, "warc_index", &payload, 20),
        queue_b.enqueue_unique_upload_job(&upload_id, "warc_index", &payload, 20)
    );
    let enqueue_a = enqueue_a.expect("enqueue a");
    let enqueue_b = enqueue_b.expect("enqueue b");
    assert_eq!(
        usize::from(enqueue_a.is_some()) + usize::from(enqueue_b.is_some()),
        1,
        "one concurrent enqueue wins"
    );
    let warc_job = enqueue_a.or(enqueue_b).expect("winning job");
    let warc_jobs: i64 = db::query_scalar("SELECT COUNT(*) FROM jobs WHERE kind = 'warc_index'")
        .fetch_one(&pool)
        .await
        .expect("count warc jobs");
    assert_eq!(warc_jobs, 1);
    let bound: Option<String> = db::query_scalar("SELECT warc_job_id FROM uploads WHERE id = ?")
        .bind(&upload_id)
        .fetch_one(&pool)
        .await
        .expect("bound job");
    assert_eq!(bound.as_deref(), Some(warc_job.as_str()));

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

    // Wayback range queries rely on the C-collation index and comparisons.
    let index_count: i64 = db::query_scalar(
        "SELECT COUNT(*) FROM pg_indexes
         WHERE schemaname = 'public' AND indexname = 'idx_web_captures_url_key_c'",
    )
    .fetch_one(&pool)
    .await
    .expect("collation index");
    assert_eq!(index_count, 1, "0020 C-collation index must exist");

    for (timestamp, url, status) in [
        ("20000101000000", "http://example.com/a", Some(200)),
        ("20000102000000", "http://a.example.com/", Some(200)),
        ("20000103000000", "http://example.community/a", Some(404)),
        ("20000104000000", "https://example.com/a", Some(301)),
        ("20000101060000", "http://example.com/page", Some(301)),
        ("20000101120000", "http://example.com/page", Some(200)),
        ("20000201000000", "http://example.com/page", Some(404)),
        ("20010101000000", "http://example.com/page", Some(200)),
        ("20000101000000", "http://example.com/null-status", None),
    ] {
        let mut capture = localwayback_ia::repo::NewCapture::new(
            url.to_string(),
            timestamp.to_string(),
            "ia_cdx",
            "ia_wayback",
        );
        capture.status = status;
        capture.digest = Some(format!("sha1:{timestamp}"));
        localwayback_ia::repo::insert_capture(&pool, &capture)
            .await
            .expect("wayback capture");
    }
    let root = localwayback_ia::canonical::host_key("example.com").expect("host key");
    let root_ranges = vec![localwayback_ia::canonical::prefix_range(&root)];

    assert_eq!(localwayback_ia::repo::count(&pool).await.expect("count"), 9);
    assert_eq!(
        localwayback_ia::repo::count_with_payload(&pool)
            .await
            .expect("payload count"),
        0
    );
    assert_eq!(
        localwayback_ia::repo::count_sites(&pool)
            .await
            .expect("sites count"),
        3
    );
    let all_sites = localwayback_ia::repo::list_all_sites(&pool)
        .await
        .expect("all sites");
    assert_eq!(all_sites.len(), 3);
    assert_eq!(all_sites[0].host_key, "com,example");
    assert_eq!(all_sites[0].captures, 7);
    assert_eq!(all_sites[0].urls, 3);
    let subdomain = all_sites
        .iter()
        .find(|site| site.host_key == "com,example,a")
        .expect("a.example.com site");
    assert_eq!(subdomain.captures, 1);
    assert!(
        all_sites
            .iter()
            .any(|site| site.host_key == "community,example")
    );

    let site_urls = localwayback_ia::repo::list_site_urls(&pool, &root_ranges, None, 10, 0)
        .await
        .expect("site urls");
    assert_eq!(site_urls.len(), 3);
    assert_eq!(
        site_urls
            .iter()
            .map(|row| row.url_key.as_str())
            .collect::<Vec<_>>(),
        vec![
            "com,example)/page",
            "com,example)/a",
            "com,example)/null-status"
        ]
    );
    let a = site_urls
        .iter()
        .find(|row| row.url_key == "com,example)/a")
        .expect("a row");
    assert_eq!(a.captures, 2);
    assert_eq!(a.original_url, "https://example.com/a");
    assert_eq!(a.last_status, Some(301));
    let page = site_urls
        .iter()
        .find(|row| row.url_key == "com,example)/page")
        .expect("page row");
    assert_eq!(page.captures, 4);
    assert_eq!(page.first_ts, "20000101060000");
    assert_eq!(page.last_ts, "20010101000000");
    assert_eq!(page.original_url, "http://example.com/page");
    assert_eq!(page.last_status, Some(200));
    let null_status = site_urls
        .iter()
        .find(|row| row.url_key == "com,example)/null-status")
        .expect("null status row");
    assert_eq!(null_status.last_status, None);

    // Status-band variants exercise outer + correlated-subquery bind numbering.
    use localwayback_ia::repo::StatusBand;
    assert_eq!(
        localwayback_ia::repo::count_site_urls(&pool, &root_ranges, None)
            .await
            .expect("root count"),
        3
    );
    for (band, expected_count) in [
        (StatusBand::Success, 2),
        (StatusBand::Redirect, 2),
        (StatusBand::Error, 1),
    ] {
        assert_eq!(
            localwayback_ia::repo::count_site_urls(&pool, &root_ranges, Some(band))
                .await
                .expect("band count"),
            expected_count,
            "{band:?}"
        );
        let rows = localwayback_ia::repo::list_site_urls(&pool, &root_ranges, Some(band), 10, 0)
            .await
            .expect("band rows");
        assert_eq!(
            rows.len(),
            usize::try_from(expected_count).expect("count"),
            "{band:?}"
        );
        assert!(rows.iter().all(|row| row.last_status.is_some()), "{band:?}");
    }
    let ok_rows = localwayback_ia::repo::list_site_urls(
        &pool,
        &root_ranges,
        Some(StatusBand::Success),
        10,
        0,
    )
    .await
    .expect("success rows");
    let ok_a = ok_rows
        .iter()
        .find(|row| row.url_key == "com,example)/a")
        .expect("success a");
    assert_eq!(ok_a.captures, 1);
    assert_eq!(ok_a.original_url, "http://example.com/a");
    assert_eq!(ok_a.last_status, Some(200));
    let err_rows =
        localwayback_ia::repo::list_site_urls(&pool, &root_ranges, Some(StatusBand::Error), 10, 0)
            .await
            .expect("error rows");
    assert_eq!(err_rows[0].url_key, "com,example)/page");
    assert_eq!(err_rows[0].last_status, Some(404));
    assert_eq!(
        localwayback_ia::repo::list_site_urls(
            &pool,
            &root_ranges,
            Some(StatusBand::Redirect),
            1,
            0
        )
        .await
        .expect("redirect first page")
        .len(),
        1
    );

    // Path prefix range only includes /page URLs.
    let prefix_ranges = vec![localwayback_ia::canonical::prefix_range(
        "com,example)/page",
    )];
    let prefix_urls = localwayback_ia::repo::list_site_urls(&pool, &prefix_ranges, None, 10, 0)
        .await
        .expect("prefix urls");
    assert_eq!(prefix_urls.len(), 1);
    assert_eq!(prefix_urls[0].url_key, "com,example)/page");
    assert_eq!(
        localwayback_ia::repo::count_site_urls(&pool, &prefix_ranges, None)
            .await
            .expect("prefix count"),
        1
    );

    // Domain wildcard includes bare host + subdomains, not example.community.
    let base = root.trim_end_matches(')');
    let domain_ranges = vec![
        localwayback_ia::canonical::prefix_range(&root),
        localwayback_ia::canonical::prefix_range(&format!("{base},")),
    ];
    let domain_count = localwayback_ia::repo::count_site_urls(&pool, &domain_ranges, None)
        .await
        .expect("domain count");
    assert_eq!(
        domain_count, 4,
        "bare host plus subdomain; boundary host example.community is excluded"
    );
    let domain_urls = localwayback_ia::repo::list_site_urls(&pool, &domain_ranges, None, 10, 0)
        .await
        .expect("domain urls");
    assert_eq!(domain_urls.len(), 4);
    assert!(
        domain_urls
            .iter()
            .any(|row| row.url_key == "com,example,a)/")
    );
    assert!(
        domain_urls
            .iter()
            .all(|row| !row.url_key.contains("community"))
    );

    let page_keys = localwayback_ia::url_key_variants("http://example.com/page");
    assert_eq!(
        localwayback_ia::repo::counts_by_year_band(&pool, &page_keys, None)
            .await
            .expect("years"),
        vec![("2000".to_string(), 3), ("2001".to_string(), 1)]
    );
    assert_eq!(
        localwayback_ia::repo::counts_by_year_band(&pool, &page_keys, Some(StatusBand::Success))
            .await
            .expect("ok years"),
        vec![("2000".to_string(), 1), ("2001".to_string(), 1)]
    );
    assert_eq!(
        localwayback_ia::repo::counts_by_year_band(&pool, &page_keys, Some(StatusBand::Redirect))
            .await
            .expect("redirect years"),
        vec![("2000".to_string(), 1)]
    );
    assert_eq!(
        localwayback_ia::repo::counts_by_month(&pool, &page_keys, "2000", None)
            .await
            .expect("months"),
        vec![("01".to_string(), 2), ("02".to_string(), 1)]
    );
    assert_eq!(
        localwayback_ia::repo::counts_by_month(
            &pool,
            &page_keys,
            "2000",
            Some(StatusBand::Success)
        )
        .await
        .expect("ok months"),
        vec![("01".to_string(), 1)]
    );
    assert_eq!(
        localwayback_ia::repo::counts_by_day(&pool, &page_keys, "2000", None)
            .await
            .expect("days"),
        vec![("20000101".to_string(), 2), ("20000201".to_string(), 1)]
    );
    assert_eq!(
        localwayback_ia::repo::counts_by_day(&pool, &page_keys, "2000", Some(StatusBand::Redirect))
            .await
            .expect("redirect days"),
        vec![("20000101".to_string(), 1)]
    );
    let day_rows = localwayback_ia::repo::list_for_day(&pool, &page_keys, "20000101", None, 100)
        .await
        .expect("day rows");
    assert_eq!(day_rows.len(), 2);
    assert_eq!(day_rows[0].timestamp_14, "20000101060000");
    assert_eq!(day_rows[0].status, Some(301));
    assert_eq!(day_rows[1].timestamp_14, "20000101120000");
    assert_eq!(day_rows[1].status, Some(200));
    assert_eq!(
        localwayback_ia::repo::list_for_day(
            &pool,
            &page_keys,
            "20000101",
            Some(StatusBand::Success),
            100
        )
        .await
        .expect("day ok")
        .len(),
        1
    );
    assert_eq!(
        localwayback_ia::repo::list_for_day(
            &pool,
            &page_keys,
            "20000201",
            Some(StatusBand::Error),
            100
        )
        .await
        .expect("day error")
        .len(),
        1
    );
    assert_eq!(
        localwayback_ia::repo::count_for_keys_band(&pool, &page_keys, Some(StatusBand::Error))
            .await
            .expect("keys band count"),
        1
    );
    assert_eq!(
        localwayback_ia::repo::list_for_keys_band(
            &pool,
            &page_keys,
            Some(StatusBand::Redirect),
            100
        )
        .await
        .expect("keys band list")
        .len(),
        1
    );
}
