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
    state_with(crawl_enabled, with_queue, |_| {}).await
}

async fn state_with(
    crawl_enabled: bool,
    with_queue: bool,
    configure: impl FnOnce(&mut Config),
) -> Arc<AppState> {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config {
        database: DatabaseConfig {
            url: format!("sqlite://{}", dir.path().join("web.db").display()),
            max_connections: 2,
        },
        ..Config::default()
    };
    config.crawl.enabled = crawl_enabled;
    configure(&mut config);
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
    assert!(
        html.contains("id=\"web-empty\""),
        "empty state missing: {html}"
    );
    assert!(html.contains("Nothing captured yet"), "{html}");
    assert!(
        html.contains("id=\"web-actions\""),
        "actions panel missing: {html}"
    );
    assert!(html.contains("Get more captures"), "{html}");
    assert!(
        !html.contains("class=\"cols-aside\""),
        "zero-capture actions should sit in the main column: {html}"
    );
    let empty_at = html.find("id=\"web-empty\"").expect("empty state");
    let actions_at = html.find("id=\"web-actions\"").expect("actions panel");
    assert!(
        empty_at < actions_at,
        "empty state should precede actions: {html}"
    );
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
    let forms = section(&html, "id=\"web-backfill\"", "</section>");
    assert!(!forms.contains(" disabled"), "everything is available");
}

#[tokio::test]
async fn lookup_with_captures_still_offers_recapture_and_watch() {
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
    assert!(
        html.contains("1 capture on 1 Jan 2000, 1 without stored copy"),
        "plain summary missing: {html}"
    );
    assert!(html.contains("class=\"cols-aside\""), "{html}");
    assert!(html.contains("wb-side"), "sticky sidebar missing: {html}");
    assert!(html.contains("Get more captures"), "{html}");
    assert!(html.contains("action=\"/web/backfill\""), "{html}");
    assert!(html.contains("action=\"/web/capture\""), "{html}");
    assert!(html.contains("action=\"/web/watch\""), "{html}");
    assert_eq!(
        html.matches(&format!("type=\"hidden\" name=\"url\" value=\"{PAGE}\""))
            .count(),
        3,
        "each form carries the exact URL"
    );
    assert!(html.contains("Capture now"), "{html}");
    assert!(html.contains("Watch"), "{html}");
    assert!(html.contains("Import from Internet Archive"), "{html}");
    assert!(html.contains("not stored"), "{html}");
    let main_at = html.find("id=\"web-captures\"").expect("captures table");
    let actions_at = html.find("id=\"web-actions\"").expect("actions panel");
    assert!(
        main_at < actions_at,
        "actions panel should sit in the sidebar after the captures list"
    );
}

#[tokio::test]
async fn disabled_crawler_disables_capture_and_watch_but_not_backfill() {
    let state = state(false, true).await;
    let (_, html) = get(content::router_with_state(state), PAGE_QUERY).await;
    assert!(html.contains("id=\"web-crawl-disabled\""), "{html}");
    assert!(html.contains("href=\"/admin/crawl\""));
    assert!(html.contains("[crawl] enabled = true"));
    let backfill = section(&html, "id=\"web-backfill\"", "</section>");
    assert!(!backfill.contains(" disabled"), "backfill stays available");
    let capture = section(&html, "id=\"web-capture\"", "id=\"web-watch\"");
    assert!(capture.contains("type=\"submit\" disabled"));
    let watch = section(&html, "id=\"web-watch\"", "id=\"web-backfill\"");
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
    assert!(html.contains("Import queued"), "{html}");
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
    // One page; its pictures and styles do not count towards the limits.
    assert_eq!(scope["max_pages"], 1);
    assert_eq!(scope["max_depth"], 0);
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
async fn capture_can_also_save_the_pages_under_it() {
    let state = state(true, true).await;
    let router = content::router_with_state(state.clone());
    let (_, location) = post(
        router.clone(),
        "/web/capture",
        &format!("{PAGE_FORM}&reach=linked"),
    )
    .await;
    assert!(
        location.contains("queued=capture&state=started"),
        "{location}"
    );
    let created = seeds(&state).await;
    let scope: serde_json::Value = serde_json::from_str(&created[0].scope_json).expect("scope");
    assert_eq!(scope["max_pages"], 50);
    assert_eq!(scope["max_depth"], 2);

    let (_, refused) = post(
        router,
        "/web/capture",
        &format!("{PAGE_FORM}&reach=everything"),
    )
    .await;
    assert!(refused.contains("error="), "{refused}");
}

#[tokio::test]
async fn the_front_page_form_saves_and_shows_progress() {
    let state = state(true, true).await;
    let router = content::router_with_state(state.clone());
    let (_, landing) = get(router.clone(), "/web").await;
    let form = section(&landing, "id=\"web-save\"", "</section>");
    assert!(form.contains("action=\"/web/capture\""), "{form}");
    assert!(form.contains("name=\"reach\""), "{form}");

    // The form's Repeat list goes through the same address.
    let (_, location) = post(
        router.clone(),
        "/web/capture",
        "url=93.184.216.34%2Fpage&reach=page&schedule=hourly",
    )
    .await;
    assert!(
        location.contains("queued=watch&state=started&schedule=hourly"),
        "{location}"
    );
    assert_eq!(
        seeds(&state).await[0].schedule_cron.as_deref(),
        Some("@hourly")
    );
    let (_, html) = get(router.clone(), &location).await;
    let progress = section(&html, "id=\"web-progress\"", "</section>");
    assert!(progress.contains("data-live-active"), "{progress}");

    let (_, refused) = post(
        router,
        "/web/capture",
        "url=93.184.216.34%2Fother&schedule=yearly",
    )
    .await;
    assert!(refused.contains("error="), "{refused}");
    assert_eq!(seeds(&state).await.len(), 1);
}

#[tokio::test]
async fn the_front_page_says_when_saving_is_off() {
    let router = content::router_with_state(state(false, true).await);
    let (_, landing) = get(router, "/web").await;
    assert!(landing.contains("id=\"web-save-off\""), "{landing}");
    assert!(!landing.contains("action=\"/web/capture\""), "{landing}");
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

const REPO: &str = "https://github.com/octocat/Hello-World";
const REPO_FORM: &str = "url=https%3A%2F%2Fgithub.com%2Foctocat%2FHello-World";

/// Lets a capture of `github.com` through without resolving DNS.
fn allow_github(config: &mut Config) {
    config.crawl.allow_private_targets = true;
    config.crawl.private_allowlist = vec!["github.com".to_string()];
}

async fn repos(state: &Arc<AppState>) -> Vec<localwayback_git::GitRepoRecord> {
    localwayback_git::store::list_repos(&state.pool)
        .await
        .expect("repos")
}

async fn git_jobs(state: &Arc<AppState>) -> Vec<JobRecord> {
    jobs(state)
        .await
        .into_iter()
        .filter(|job| job.kind == "git_repo_sync")
        .collect()
}

fn job_repo_id(job: &JobRecord) -> String {
    let payload: serde_json::Value = serde_json::from_str(&job.payload_json).expect("payload");
    payload["repo_id"].as_str().expect("repo_id").to_string()
}

#[tokio::test]
async fn capturing_a_repository_url_also_queues_a_git_mirror() {
    let state = state_with(true, true, allow_github).await;
    let router = content::router_with_state(state.clone());
    let (status, location) = post(router.clone(), "/web/capture", REPO_FORM).await;
    assert!(status.is_redirection(), "{status}");
    assert!(
        location.contains("queued=capture&state=started"),
        "{location}"
    );
    assert!(
        location.contains("&git=queued&repo=octocat%2FHello-World"),
        "{location}"
    );

    assert_eq!(seeds(&state).await.len(), 1, "the crawl seed still exists");
    assert_eq!(runs(&state).await, 1);
    assert!(
        jobs(&state)
            .await
            .iter()
            .any(|job| job.kind == "crawl_seed_expand")
    );
    let created = repos(&state).await;
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].owner, "octocat");
    assert_eq!(created[0].name, "Hello-World");
    assert_eq!(created[0].source_name, "default");
    assert_eq!(created[0].upstream_url, REPO);
    let sync = git_jobs(&state).await;
    assert_eq!(sync.len(), 1);
    assert_eq!(job_repo_id(&sync[0]), created[0].id);
    assert_eq!(sync[0].priority, 100);

    let (_, html) = get(router.clone(), &location).await;
    assert!(html.contains("Capture queued"), "{html}");
    assert!(
        html.contains("A git mirror was also queued for octocat/Hello-World."),
        "{html}"
    );

    let (_, again) = post(router.clone(), "/web/capture", REPO_FORM).await;
    assert!(again.contains("&git=exists&repo="), "{again}");
    assert_eq!(repos(&state).await.len(), 1, "no duplicate repository");
    assert_eq!(
        git_jobs(&state).await.len(),
        2,
        "a repeat queues another sync"
    );
    let (_, html) = get(router, &again).await;
    assert!(
        html.contains("A git mirror was already registered and was queued again."),
        "{html}"
    );
}

#[tokio::test]
async fn watch_and_backfill_also_queue_a_git_mirror() {
    let state = state_with(true, true, allow_github).await;
    let router = content::router_with_state(state.clone());
    let (_, location) = post(
        router.clone(),
        "/web/watch",
        "url=github.com%2Foctocat%2FHello-World&schedule=weekly",
    )
    .await;
    assert!(
        location.contains("queued=watch&state=started"),
        "{location}"
    );
    assert!(location.contains("&git=queued&repo=octocat%2FHello-World"));
    assert_eq!(seeds(&state).await.len(), 1);
    assert_eq!(repos(&state).await.len(), 1);
    assert_eq!(git_jobs(&state).await.len(), 1);

    let (_, location) = post(
        router.clone(),
        "/web/backfill",
        "url=http%3A%2F%2F93.184.216.34%2Focto%2Fwidgets.git",
    )
    .await;
    assert!(location.contains("queued=backfill"), "{location}");
    assert!(
        location.contains("&git=queued&repo=octo%2Fwidgets"),
        "{location}"
    );
    assert!(
        jobs(&state)
            .await
            .iter()
            .any(|job| job.kind == "ia_cdx_ingest")
    );
    assert_eq!(repos(&state).await.len(), 2);
    assert_eq!(git_jobs(&state).await.len(), 2);
    let (_, html) = get(router, &location).await;
    assert!(html.contains("Import queued"), "{html}");
    assert!(
        html.contains("A git mirror was also queued for octo/widgets."),
        "{html}"
    );
}

#[tokio::test]
async fn ordinary_and_forge_page_urls_do_not_create_a_git_mirror() {
    let state = state_with(true, true, allow_github).await;
    let router = content::router_with_state(state.clone());
    let (_, location) = post(router.clone(), "/web/capture", PAGE_FORM).await;
    assert!(location.contains("queued=capture"), "{location}");
    assert!(!location.contains("git="), "{location}");

    for page in [
        "https%3A%2F%2Fgithub.com%2Foctocat%2FHello-World%2Fissues%2F1",
        "https%3A%2F%2Fgithub.com%2Foctocat%2FHello-World%2Ftree%2Fmain",
    ] {
        let (_, location) = post(router.clone(), "/web/capture", &format!("url={page}")).await;
        assert!(location.contains("queued=capture"), "{location}");
        assert!(!location.contains("git="), "{location}");
    }
    assert_eq!(seeds(&state).await.len(), 3);
    assert!(repos(&state).await.is_empty());
    assert!(git_jobs(&state).await.is_empty());
}

#[tokio::test]
async fn a_git_registration_failure_does_not_block_the_capture() {
    let state = state_with(true, true, |config| {
        allow_github(config);
        config.git.allowed_protocols = vec!["ssh".to_string()];
    })
    .await;
    let router = content::router_with_state(state.clone());
    let (status, location) = post(router.clone(), "/web/capture", REPO_FORM).await;
    assert!(status.is_redirection(), "{status}");
    assert!(
        location.contains("queued=capture&state=started"),
        "{location}"
    );
    assert!(location.contains("&git=error&detail="), "{location}");
    assert_eq!(seeds(&state).await.len(), 1, "the crawl was still queued");
    assert_eq!(runs(&state).await, 1);
    assert!(repos(&state).await.is_empty());
    assert!(git_jobs(&state).await.is_empty());

    let (_, html) = get(router, &location).await;
    assert!(html.contains("Capture queued"), "{html}");
    assert!(
        html.contains("This looks like a git repository, but it could not be registered:"),
        "{html}"
    );
    assert!(html.contains("s-warn-box"), "{html}");
    assert!(!html.contains("A git mirror was also queued"), "{html}");
}
