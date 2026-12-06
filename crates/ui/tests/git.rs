//! `/git` has a paste form: `POST /git/add` registers a repository and queues
//! one `git_repo_sync` job. Nothing is cloned in the request, and no test
//! touches the network: only the database and the queue.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use localwayback_app::AppState;
use localwayback_core::config::{Config, DatabaseConfig};
use localwayback_core::db;
use localwayback_core::jobs::{JobQueue, JobRecord};
use localwayback_git::store as git_store;
use localwayback_ingest::IngestService;
use localwayback_storage::StorageRouter;
use localwayback_ui::content;
use tower::ServiceExt;

const REPO_FORM: &str = "url=https%3A%2F%2F93.184.216.34%2Focto%2Fwidgets.git&source=";

async fn state(with_queue: bool) -> Arc<AppState> {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config {
        database: DatabaseConfig {
            url: format!("sqlite://{}", dir.path().join("git.db").display()),
            max_connections: 2,
        },
        ..Config::default()
    };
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

async fn repos(state: &Arc<AppState>) -> Vec<localwayback_git::GitRepoRecord> {
    git_store::list_repos(&state.pool).await.expect("repos")
}

async fn source_count(state: &Arc<AppState>) -> i64 {
    localwayback_core::db::query_scalar("SELECT COUNT(*) FROM git_sources")
        .fetch_one(&state.pool)
        .await
        .expect("sources")
}

async fn sync_jobs(state: &Arc<AppState>) -> Vec<JobRecord> {
    state
        .jobs
        .as_ref()
        .expect("queue")
        .list(100)
        .await
        .expect("jobs")
        .into_iter()
        .filter(|job| job.kind == "git_repo_sync")
        .collect()
}

fn job_repo_id(job: &JobRecord) -> String {
    let payload: serde_json::Value = serde_json::from_str(&job.payload_json).expect("payload");
    payload["repo_id"].as_str().expect("repo_id").to_string()
}

#[tokio::test]
async fn the_index_has_a_paste_form() {
    let state = state(true).await;
    let (status, html) = get(content::router_with_state(state), "/git").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains("method=\"post\" action=\"/git/add\""),
        "{html}"
    );
    assert!(html.contains("name=\"url\""));
    assert!(html.contains("name=\"source\""));
    assert!(html.contains("Archive repository"));
    assert!(!html.contains("id=\"git-queue-off\""), "queue is running");
    assert!(
        !html.contains("id=\"git-flash\""),
        "no flash without a result"
    );
}

#[tokio::test]
async fn the_index_says_when_the_queue_is_not_running() {
    let state = state(false).await;
    let (_, html) = get(content::router_with_state(state), "/git").await;
    assert!(html.contains("id=\"git-queue-off\""), "{html}");
}

#[tokio::test]
async fn add_registers_one_repository_and_queues_exactly_one_sync() {
    let state = state(true).await;
    let router = content::router_with_state(state.clone());
    let (status, location) = post(router.clone(), "/git/add", REPO_FORM).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        location,
        "/git?added=octo/widgets&state=created&queue=queued"
    );

    let created = repos(&state).await;
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].owner, "octo");
    assert_eq!(created[0].name, "widgets");
    assert_eq!(created[0].source_name, "default");
    assert_eq!(
        created[0].upstream_url,
        "https://93.184.216.34/octo/widgets.git"
    );
    assert_eq!(source_count(&state).await, 1);
    assert!(
        created[0].last_fetch_at.is_none(),
        "nothing is cloned in the request"
    );

    let sync = sync_jobs(&state).await;
    assert_eq!(sync.len(), 1);
    assert_eq!(job_repo_id(&sync[0]), created[0].id);
    assert_eq!(sync[0].priority, 100);
    assert_eq!(sync[0].status, "queued");

    let (status, html) = get(router, &location).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("id=\"git-flash\""), "{html}");
    assert!(
        html.contains("Registered octo/widgets and queued a sync."),
        "{html}"
    );
    assert!(html.contains("s-ok-box"));
    assert!(html.contains("href=\"/git/default/octo/widgets\""));
}

#[tokio::test]
async fn adding_the_same_repository_again_says_so() {
    let state = state(true).await;
    let router = content::router_with_state(state.clone());
    post(router.clone(), "/git/add", REPO_FORM).await;
    let (status, location) = post(router.clone(), "/git/add", REPO_FORM).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        location,
        "/git?added=octo/widgets&state=exists&queue=queued"
    );
    assert_eq!(repos(&state).await.len(), 1);
    assert_eq!(source_count(&state).await, 1);
    assert_eq!(
        sync_jobs(&state).await.len(),
        2,
        "a repeat queues a re-sync"
    );

    let (_, html) = get(router, &location).await;
    assert!(
        html.contains("octo/widgets is already registered. A sync was queued again."),
        "{html}"
    );
}

#[tokio::test]
async fn a_named_source_is_used_and_a_bad_one_is_refused() {
    let state = state(true).await;
    let router = content::router_with_state(state.clone());
    let (_, location) = post(
        router.clone(),
        "/git/add",
        "url=https%3A%2F%2F93.184.216.34%2Focto%2Fwidgets.git&source=mirrors",
    )
    .await;
    assert!(
        location.starts_with("/git?added=octo/widgets"),
        "{location}"
    );
    assert_eq!(repos(&state).await[0].source_name, "mirrors");

    let (status, location) = post(
        router.clone(),
        "/git/add",
        "url=https%3A%2F%2F93.184.216.34%2Fother%2Frepo.git&source=a%2Fb",
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(location.starts_with("/git?error="), "{location}");
    assert_eq!(repos(&state).await.len(), 1);
    assert_eq!(sync_jobs(&state).await.len(), 1);
}

#[tokio::test]
async fn empty_and_bad_urls_flash_an_error_and_change_nothing() {
    let state = state(true).await;
    let router = content::router_with_state(state.clone());
    for (form, expected) in [
        ("url=++&source=", "A repository URL is required."),
        ("url=&source=", "A repository URL is required."),
        (
            "url=https%3A%2F%2F93.184.216.34%2Fonlyone&source=",
            "Could not register that repository",
        ),
        (
            "url=ext%3A%3Ash%20-c%20true&source=",
            "Could not register that repository",
        ),
        (
            "url=%2Fsrv%2Fgit%2Facme%2Fwidgets&source=",
            "Could not register that repository",
        ),
    ] {
        let (status, location) = post(router.clone(), "/git/add", form).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{form}");
        assert!(location.starts_with("/git?error="), "{form}: {location}");
        let (_, html) = get(router.clone(), &location).await;
        assert!(html.contains("s-bad-box"), "{form}: {html}");
        assert!(html.contains(expected), "{form}: {html}");
    }
    assert!(repos(&state).await.is_empty());
    assert!(sync_jobs(&state).await.is_empty());
}

#[tokio::test]
async fn without_a_queue_the_repository_is_registered_but_no_sync_is_claimed() {
    let state = state(false).await;
    let router = content::router_with_state(state.clone());
    let (status, location) = post(router.clone(), "/git/add", REPO_FORM).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        location,
        "/git?added=octo/widgets&state=created&queue=unavailable"
    );
    assert_eq!(repos(&state).await.len(), 1);

    let (_, html) = get(router, &location).await;
    assert!(html.contains("s-warn-box"), "{html}");
    assert!(
        html.contains("the job queue is not running, so no sync was started"),
        "{html}"
    );
    assert!(!html.contains("queued a sync"), "{html}");
}

#[tokio::test]
async fn the_index_shows_sync_state_and_can_queue_another_sync() {
    let state = state(true).await;
    let router = content::router_with_state(state.clone());
    post(router.clone(), "/git/add", REPO_FORM).await;

    let (_, html) = get(router.clone(), "/git").await;
    assert!(html.contains(">queued<"), "queued state missing: {html}");
    assert!(html.contains("action=\"/git/default/octo/widgets/sync\""));
    assert!(
        html.contains("type=\"submit\" disabled"),
        "a queued sync must disable the button: {html}"
    );

    let (status, location) = post(router.clone(), "/git/default/octo/widgets/sync", "").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(
        location.starts_with("/git?sync=queued&repo=octo%2Fwidgets"),
        "{location}"
    );
    assert_eq!(sync_jobs(&state).await.len(), 2);

    let (_, html) = get(router, &location).await;
    assert!(html.contains("id=\"git-flash\""), "{html}");
    assert!(html.contains("Queued a sync for octo/widgets."), "{html}");
}
