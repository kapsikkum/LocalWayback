//! `/web?url=` with no local captures offers three real actions: backfill from
//! the Internet Archive, capture now, and capture + watch. Every test uses IP
//! literals so nothing resolves DNS or reaches the network.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use localwayback_app::AppState;
use localwayback_core::config::{Config, DatabaseConfig};
use localwayback_core::db;
use localwayback_core::jobs::{JobQueue, JobRecord};
use localwayback_crawl::{SeedKind, repo as crawl_repo};
use localwayback_ia::repo::{self, NewCapture};
use localwayback_ingest::IngestService;
use localwayback_storage::StorageRouter;
use localwayback_ui::content;
use tower::ServiceExt;

const PAGE: &str = "http://93.184.216.34/page";
const PAGE_FORM: &str = "url=http%3A%2F%2F93.184.216.34%2Fpage";
const PAGE_QUERY: &str = "/web?url=http%3A%2F%2F93.184.216.34%2Fpage";

async fn state(crawl_enabled: bool, with_queue: bool) -> Arc<AppState> {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config {
        database: DatabaseConfig {
            url: format!("sqlite://{}", dir.path().join("web.db").display()),
            max_connections: 2,
        },
        ..Config::default()
    };
    config.crawl.enabled = crawl_enabled;
    config.storage.data_dir = dir.path().join("data");
    config.storage.tiers[0].root = Some(dir.path().join("hot"));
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
    let jobs =
        with_queue.then(|| Arc::new(JobQueue::new(pool.clone(), "test", Duration::from_secs(60))));
    let state = AppState::new(
        pool,
        router,
        ingest,
        Arc::new(config),
        dir.path().join("data"),
        false,
        jobs,
        None,
    );
    std::mem::forget(dir);
    state
}

async fn get(router: Router, uri: &str) -> (StatusCode, String) {
    let res = router
        .oneshot(Request::get(uri).body(Body::empty()).expect("request"))
        .await
        .expect("response");
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 8 * 1024 * 1024)
        .await
        .expect("body");
    (status, String::from_utf8_lossy(&bytes).to_string())
}

/// POST a urlencoded form; returns the status and the redirect target.
async fn post(router: Router, uri: &str, body: &str) -> (StatusCode, String) {
    let res = router
        .oneshot(
            Request::post(uri)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(body.to_string()))
                .expect("request"),
        )
        .await
        .expect("response");
    let location = res
        .headers()
        .get("location")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    (res.status(), location)
}

async fn jobs(state: &Arc<AppState>) -> Vec<JobRecord> {
    state
        .jobs
        .as_ref()
        .expect("queue")
        .list(100)
        .await
        .expect("jobs")
}

async fn seeds(state: &Arc<AppState>) -> Vec<localwayback_crawl::Seed> {
    crawl_repo::list_seeds(&state.pool).await.expect("seeds")
}

async fn runs(state: &Arc<AppState>) -> usize {
    crawl_repo::list_runs(&state.pool, 100)
        .await
        .expect("runs")
        .len()
}

fn section<'a>(html: &'a str, from: &str, to: &str) -> &'a str {
    let start = html.find(from).unwrap_or_else(|| panic!("{from} missing"));
    let rest = &html[start..];
    let end = rest.find(to).unwrap_or(rest.len());
    &rest[..end]
}

#[tokio::test]
async fn empty_lookup_shows_the_three_actions() {
    let state = state(true, true).await;
    let (status, html) = get(content::router_with_state(state), PAGE_QUERY).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("action=\"/web/backfill\""), "{html}");
    assert!(html.contains("action=\"/web/capture\""));
    assert!(html.contains("action=\"/web/watch\""));
    assert_eq!(
        html.matches(&format!("type=\"hidden\" name=\"url\" value=\"{PAGE}\""))
            .count(),
        3,
        "each form carries the exact URL"
    );
    assert!(html.contains("name=\"schedule\""));
    for option in ["hourly", "weekly"] {
        assert!(html.contains(&format!("<option value=\"{option}\">")));
    }
    assert!(html.contains("<option value=\"daily\" selected>"));
    assert!(!html.contains("web-crawl-disabled"));
    let forms = section(&html, "id=\"web-backfill\"", "class=\"cols-aside\"");
    assert!(!forms.contains(" disabled"), "everything is available");
}

#[tokio::test]
async fn lookup_with_captures_offers_no_actions() {
    let state = state(true, true).await;
    let mut capture = NewCapture::new(
        PAGE.to_string(),
        "20000101000000".to_string(),
        "ia_cdx",
        "ia_wayback",
    );
    capture.status = Some(200);
    repo::insert_capture(&state.pool, &capture)
        .await
        .expect("insert");
    let (status, html) = get(content::router_with_state(state), PAGE_QUERY).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("1 total"), "{html}");
    assert!(!html.contains("/web/backfill"));
    assert!(!html.contains("/web/capture"));
    assert!(!html.contains("/web/watch"));
}

#[tokio::test]
async fn disabled_crawler_disables_capture_and_watch_but_not_backfill() {
    let state = state(false, true).await;
    let (_, html) = get(content::router_with_state(state), PAGE_QUERY).await;
    assert!(html.contains("id=\"web-crawl-disabled\""), "{html}");
    assert!(html.contains("href=\"/admin/crawl\""));
    assert!(html.contains("[crawl] enabled = true"));
    let backfill = section(&html, "id=\"web-backfill\"", "id=\"web-capture\"");
    assert!(!backfill.contains(" disabled"), "backfill stays available");
    let capture = section(&html, "id=\"web-capture\"", "id=\"web-watch\"");
    assert!(capture.contains("type=\"submit\" disabled"));
    let watch = section(&html, "id=\"web-watch\"", "class=\"cols-aside\"");
    assert!(watch.contains("type=\"submit\" disabled"));
}

#[tokio::test]
async fn backfill_enqueues_the_exact_match_job() {
    let state = state(false, true).await;
    let router = content::router_with_state(state.clone());
    let (status, location) = post(router.clone(), "/web/backfill", PAGE_FORM).await;
    assert!(status.is_redirection(), "{status}");
    assert_eq!(location, format!("{PAGE_QUERY}&queued=backfill"));

    let queued = jobs(&state).await;
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].kind, "ia_cdx_ingest");
    assert_eq!(queued[0].priority, 20);
    assert_eq!(queued[0].status, "queued");
    let payload = queued[0].payload().expect("payload");
    assert_eq!(payload["url_pattern"], PAGE);
    assert_eq!(payload["match_type"], "exact");
    assert_eq!(payload["limit"], 50);
    assert_eq!(payload["max_captures"], 100);
    assert!(seeds(&state).await.is_empty(), "backfill never crawls");

    let (_, html) = get(router, &location).await;
    assert!(html.contains("Backfill queued"), "{html}");
    assert!(html.contains("background"));
    assert!(html.contains("reload"));
}

#[tokio::test]
async fn scheme_less_urls_are_accepted_and_normalized() {
    let state = state(true, true).await;
    let router = content::router_with_state(state.clone());
    let (status, html) = get(router.clone(), "/web?url=93.184.216.34%2Fpage").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains("https://93.184.216.34/page"),
        "lookup should show the normalized URL: {html}"
    );
    assert!(!html.contains("not an http(s) URL"), "{html}");

    let (status, location) = post(router, "/web/capture", "url=93.184.216.34%2Fpage").await;
    assert!(status.is_redirection(), "{status}");
    assert!(location.contains("queued=capture"), "{location}");
    let created = seeds(&state).await;
    assert_eq!(created.len(), 1);
    let entry: serde_json::Value = serde_json::from_str(&created[0].entry_json).expect("entry");
    assert_eq!(entry["url"], "https://93.184.216.34/page");
}

#[tokio::test]
async fn backfill_rejects_bad_and_private_targets_without_queueing() {
    let state = state(true, true).await;
    let router = content::router_with_state(state.clone());
    for body in [
        "url=ftp%3A%2F%2F93.184.216.34%2Ffile",
        "url=http%3A%2F%2F127.0.0.1%2Fadmin",
        "url=http%3A%2F%2F169.254.169.254%2Flatest",
        "url=not+a+url",
        "url=",
    ] {
        let (status, location) = post(router.clone(), "/web/backfill", body).await;
        assert!(status.is_redirection(), "{body}: {status}");
        assert!(location.contains("error="), "{body}: {location}");
        assert!(!location.contains("queued="), "{body}: {location}");
    }
    assert!(jobs(&state).await.is_empty());
}

#[tokio::test]
async fn backfill_without_a_queue_says_so() {
    let state = state(true, false).await;
    let (_, location) = post(
        content::router_with_state(state),
        "/web/backfill",
        PAGE_FORM,
    )
    .await;
    assert!(location.contains("error="), "{location}");
    assert!(location.contains("queue"), "{location}");
}

#[tokio::test]
async fn capture_creates_one_seed_and_run_and_duplicates_reuse_it() {
    let state = state(true, true).await;
    let router = content::router_with_state(state.clone());
    let (status, location) = post(router.clone(), "/web/capture", PAGE_FORM).await;
    assert!(status.is_redirection(), "{status}");
    assert!(location.starts_with(PAGE_QUERY), "{location}");
    assert!(
        location.contains("queued=capture&state=started"),
        "{location}"
    );

    let created = seeds(&state).await;
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].kind, SeedKind::Url);
    assert!(created[0].enabled && !created[0].paused);
    assert!(created[0].schedule_cron.is_none());
    let entry: serde_json::Value = serde_json::from_str(&created[0].entry_json).expect("entry");
    assert_eq!(entry["url"], PAGE);
    let scope: serde_json::Value = serde_json::from_str(&created[0].scope_json).expect("scope");
    assert_eq!(scope["match"], "prefix");
    assert_eq!(scope["value"], PAGE);
    assert_eq!(scope["max_pages"], 50);
    assert_eq!(scope["max_depth"], 2);
    assert_eq!(scope["same_host"], false);
    assert_eq!(runs(&state).await, 1);
    let queued = jobs(&state).await;
    assert!(queued.iter().any(|job| job.kind == "crawl_seed_expand"));

    let (_, html) = get(router.clone(), &location).await;
    assert!(html.contains("Capture queued"), "{html}");
    assert!(html.contains("runs in the background"));

    let (_, again) = post(router, "/web/capture", PAGE_FORM).await;
    assert!(again.contains("queued=capture&state=active"), "{again}");
    assert_eq!(seeds(&state).await.len(), 1, "no duplicate seed");
    assert_eq!(runs(&state).await, 1, "no second run while one is active");
}

#[tokio::test]
async fn watch_sets_the_chosen_schedule() {
    let state = state(true, true).await;
    let router = content::router_with_state(state.clone());
    let (status, location) = post(
        router.clone(),
        "/web/watch",
        &format!("{PAGE_FORM}&schedule=weekly"),
    )
    .await;
    assert!(status.is_redirection(), "{status}");
    assert!(
        location.contains("queued=watch&state=started&schedule=weekly"),
        "{location}"
    );
    let created = seeds(&state).await;
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].schedule_cron.as_deref(), Some("@weekly"));
    assert_eq!(runs(&state).await, 1);

    let (_, html) = get(router.clone(), &location).await;
    assert!(html.contains("Watch queued"), "{html}");
    assert!(html.contains("every week"));

    let (_, other) = post(
        router,
        "/web/watch",
        "url=http%3A%2F%2F93.184.216.34%2Fother&schedule=daily",
    )
    .await;
    assert!(other.contains("queued=watch"), "{other}");
    let all = seeds(&state).await;
    assert_eq!(all.len(), 2);
    assert!(
        all.iter()
            .any(|seed| seed.schedule_cron.as_deref() == Some("@daily"))
    );
}

#[tokio::test]
async fn watch_defaults_to_daily_and_refuses_unknown_schedules() {
    let state = state(true, true).await;
    let router = content::router_with_state(state.clone());
    let (_, bad) = post(
        router.clone(),
        "/web/watch",
        &format!("{PAGE_FORM}&schedule=every-second"),
    )
    .await;
    assert!(bad.contains("error="), "{bad}");
    assert!(seeds(&state).await.is_empty());
    assert_eq!(runs(&state).await, 0);

    let (_, default) = post(router, "/web/watch", PAGE_FORM).await;
    assert!(default.contains("queued=watch"), "{default}");
    assert_eq!(
        seeds(&state).await[0].schedule_cron.as_deref(),
        Some("@daily")
    );
}

#[tokio::test]
async fn disabled_crawler_blocks_capture_and_watch() {
    let state = state(false, true).await;
    let router = content::router_with_state(state.clone());
    for path in ["/web/capture", "/web/watch"] {
        let (status, location) = post(router.clone(), path, PAGE_FORM).await;
        assert!(status.is_redirection(), "{path}: {status}");
        assert!(location.contains("error="), "{path}: {location}");
        assert!(location.contains("disabled"), "{path}: {location}");
        assert!(!location.contains("queued="), "{path}: {location}");
    }
    assert!(seeds(&state).await.is_empty());
    assert_eq!(runs(&state).await, 0);
    assert!(jobs(&state).await.is_empty());

    let (_, html) = get(
        router,
        &format!("{PAGE_QUERY}&error=The+crawler+is+disabled."),
    )
    .await;
    assert!(html.contains("s-bad-box"), "{html}");
    assert!(html.contains("The crawler is disabled."));
}

#[tokio::test]
async fn capture_and_watch_refuse_private_targets() {
    let state = state(true, true).await;
    let router = content::router_with_state(state.clone());
    for path in ["/web/capture", "/web/watch"] {
        let (_, location) =
            post(router.clone(), path, "url=http%3A%2F%2F127.0.0.1%3A8450%2F").await;
        assert!(location.contains("error="), "{path}: {location}");
    }
    assert!(seeds(&state).await.is_empty());
    assert_eq!(runs(&state).await, 0);
}
