//! Wayback site/calendar queries against a real SQLite index.

use localwayback_core::config::{Config, DatabaseConfig};
use localwayback_core::db;
use localwayback_ia::canonical::{host_key, prefix_range};
use localwayback_ia::repo::{self, NewCapture, StatusBand};

async fn pool() -> sqlx::AnyPool {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config {
        database: DatabaseConfig {
            url: format!("sqlite://{}", dir.path().join("wayback.db").display()),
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

async fn capture(pool: &sqlx::AnyPool, url: &str, timestamp: &str, status: Option<i64>) {
    let mut row = NewCapture::new(
        url.to_string(),
        timestamp.to_string(),
        "ia_cdx",
        "ia_wayback",
    );
    row.status = status;
    row.mime = Some("text/html".to_string());
    row.digest = Some(format!("sha1:{timestamp}:{url}"));
    repo::insert_capture(pool, &row).await.expect("insert");
}

async fn capture_with_payload(
    pool: &sqlx::AnyPool,
    url: &str,
    timestamp: &str,
    payload_present: bool,
) {
    let mut row = NewCapture::new(
        url.to_string(),
        timestamp.to_string(),
        "ia_cdx",
        "ia_wayback",
    );
    row.status = Some(200);
    row.mime = Some("text/html".to_string());
    row.digest = Some(format!("sha1:{timestamp}:{url}"));
    row.payload_present = localwayback_core::db::DbBool(payload_present);
    repo::insert_capture(pool, &row).await.expect("insert");
}

#[tokio::test]
async fn sites_group_by_host_and_site_urls_filter_by_range_and_status() {
    let pool = pool().await;
    capture(&pool, "http://example.com/a", "20000101000000", Some(200)).await;
    capture(&pool, "https://example.com/a", "20010101000000", Some(200)).await;
    capture(&pool, "http://example.com/b", "20000102000000", Some(404)).await;
    capture(
        &pool,
        "http://www.example.com/c",
        "20020101000000",
        Some(200),
    )
    .await;
    capture(&pool, "http://other.org/", "19990101000000", Some(200)).await;

    assert_eq!(repo::count_sites(&pool).await.expect("count"), 3);
    let sites = repo::list_sites(&pool, 10, 0).await.expect("sites");
    let example = sites
        .iter()
        .find(|site| site.host_key == "com,example")
        .expect("example host");
    assert_eq!(example.captures, 3);
    assert_eq!(example.urls, 2);
    let www = sites
        .iter()
        .find(|site| site.host_key == "com,example,www")
        .expect("www host");
    assert_eq!(www.captures, 1);

    let root_key = host_key("example.com").expect("host key");
    assert_eq!(root_key, "com,example)");
    let range = vec![prefix_range(&root_key)];
    let urls = repo::list_site_urls(&pool, &range, None, 10, 0)
        .await
        .expect("urls");
    assert_eq!(urls.len(), 2);
    let a = urls
        .iter()
        .find(|row| row.url_key == "com,example)/a")
        .expect("a row");
    assert_eq!(a.captures, 2);
    assert_eq!(a.first_ts, "20000101000000");
    assert_eq!(a.last_ts, "20010101000000");
    assert_eq!(a.original_url, "https://example.com/a");
    assert_eq!(a.last_status, Some(200));

    let error_urls = repo::list_site_urls(&pool, &range, Some(StatusBand::Error), 10, 0)
        .await
        .expect("filtered urls");
    assert_eq!(error_urls.len(), 1);
    assert_eq!(error_urls[0].url_key, "com,example)/b");
    assert_eq!(
        repo::count_site_urls(&pool, &range, Some(StatusBand::Error))
            .await
            .expect("filtered count"),
        1
    );

    // `*.example.com` covers both the bare domain and subdomains.
    let base = root_key.trim_end_matches(')');
    let domain_ranges = vec![prefix_range(&root_key), prefix_range(&format!("{base},"))];
    assert_eq!(
        repo::count_site_urls(&pool, &domain_ranges, None)
            .await
            .expect("domain count"),
        3
    );
}

#[tokio::test]
async fn site_range_excludes_boundary_hosts_and_latest_respects_band() {
    let pool = pool().await;
    capture(&pool, "http://example.com/ok", "20000101000000", Some(200)).await;
    capture(&pool, "https://example.com/ok", "20010101000000", Some(404)).await;
    capture(
        &pool,
        "http://example.community/a",
        "20000101000000",
        Some(200),
    )
    .await;
    capture(&pool, "http://a.example.com/", "20000101000000", Some(200)).await;

    let root = host_key("example.com").expect("host key");
    let range = vec![prefix_range(&root)];
    let all = repo::list_site_urls(&pool, &range, None, 10, 0)
        .await
        .expect("urls");
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].original_url, "https://example.com/ok");
    assert_eq!(all[0].last_status, Some(404));
    assert!(
        all.iter().all(|row| !row.url_key.contains("community")),
        "boundary host example.community must be excluded"
    );

    let ok = repo::list_site_urls(&pool, &range, Some(StatusBand::Success), 10, 0)
        .await
        .expect("filtered urls");
    assert_eq!(ok.len(), 1);
    assert_eq!(ok[0].captures, 1);
    assert_eq!(ok[0].original_url, "http://example.com/ok");
    assert_eq!(ok[0].last_status, Some(200));

    let base = root.trim_end_matches(')');
    let domain_ranges = vec![prefix_range(&root), prefix_range(&format!("{base},"))];
    assert_eq!(
        repo::count_site_urls(&pool, &domain_ranges, None)
            .await
            .expect("domain count"),
        2
    );
}

#[tokio::test]
async fn year_month_day_queries_and_recent_order() {
    let pool = pool().await;
    capture(
        &pool,
        "http://example.com/page",
        "20010101000000",
        Some(200),
    )
    .await;
    capture(
        &pool,
        "https://example.com/page",
        "20000101000000",
        Some(200),
    )
    .await;
    capture(
        &pool,
        "http://example.com/page",
        "20000102000000",
        Some(404),
    )
    .await;
    capture(
        &pool,
        "http://example.com/page",
        "20000301000000",
        Some(301),
    )
    .await;
    let keys = localwayback_ia::url_key_variants("http://example.com/page");

    let years = repo::counts_by_year_band(&pool, &keys, None)
        .await
        .expect("years");
    assert_eq!(
        years,
        vec![("2000".to_string(), 3), ("2001".to_string(), 1)]
    );
    let ok_years = repo::counts_by_year_band(&pool, &keys, Some(StatusBand::Success))
        .await
        .expect("ok years");
    assert_eq!(
        ok_years,
        vec![("2000".to_string(), 1), ("2001".to_string(), 1)]
    );

    let months = repo::counts_by_month(&pool, &keys, "2000", None)
        .await
        .expect("months");
    assert_eq!(months, vec![("01".to_string(), 2), ("03".to_string(), 1)]);

    let days = repo::counts_by_day(&pool, &keys, "2000", None)
        .await
        .expect("days");
    assert_eq!(
        days,
        vec![
            ("20000101".to_string(), 1),
            ("20000102".to_string(), 1),
            ("20000301".to_string(), 1),
        ]
    );
    let day = repo::list_for_day(&pool, &keys, "20000101", None, 100)
        .await
        .expect("day captures");
    assert_eq!(day.len(), 1);
    assert_eq!(day[0].timestamp_14, "20000101000000");

    let recent = repo::list_recent(&pool, 10).await.expect("recent");
    assert_eq!(recent[0].timestamp_14, "20010101000000");
    assert_eq!(recent[1].timestamp_14, "20000301000000");
    assert_eq!(recent[2].timestamp_14, "20000102000000");
}

#[tokio::test]
async fn url_summary_queries_bounds_and_latest_payload_across_url_keys() {
    let pool = pool().await;
    capture_with_payload(&pool, "http://example.com/page", "20000101000000", true).await;
    capture_with_payload(&pool, "https://example.com/page", "20050101000000", false).await;
    capture_with_payload(&pool, "http://other.example/page", "19950101000000", true).await;

    let keys = localwayback_ia::url_key_variants("http://example.com/page");
    assert_eq!(
        repo::timestamp_bounds_for_keys(&pool, &keys)
            .await
            .expect("bounds"),
        Some(("20000101000000".to_string(), "20050101000000".to_string()))
    );
    let latest = repo::latest_with_payload_for_keys(&pool, &keys)
        .await
        .expect("latest payload")
        .expect("capture with payload");
    assert_eq!(
        latest.timestamp_14, "20000101000000",
        "newer capture without stored payload must be skipped"
    );
    assert_eq!(latest.original_url, "http://example.com/page");

    let only_payload_present = localwayback_ia::url_key_variants("http://example.com/only");
    assert_eq!(
        repo::timestamp_bounds_for_keys(&pool, &only_payload_present)
            .await
            .expect("missing bounds"),
        None
    );
    assert!(
        repo::latest_with_payload_for_keys(&pool, &only_payload_present)
            .await
            .expect("missing latest")
            .is_none()
    );
    assert_eq!(
        repo::timestamp_bounds_for_keys(&pool, &[])
            .await
            .expect("empty bounds"),
        None
    );
    assert!(
        repo::latest_with_payload_for_keys(&pool, &[])
            .await
            .expect("empty latest")
            .is_none()
    );
}

#[test]
fn status_band_parses_chip_values() {
    assert_eq!(StatusBand::parse("2xx"), Some(StatusBand::Success));
    assert_eq!(StatusBand::parse("3xx"), Some(StatusBand::Redirect));
    assert_eq!(StatusBand::parse("4xx-5xx"), Some(StatusBand::Error));
    assert_eq!(StatusBand::parse("4xx"), Some(StatusBand::Error));
    assert_eq!(StatusBand::parse("all"), None);
}
