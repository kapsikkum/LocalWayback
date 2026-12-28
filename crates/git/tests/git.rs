//! End-to-end git archival tests. Network calls go to a local mock server;
//! repository mirroring uses a fixture repository created with the git binary.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use localwayback_core::config::{Config, TierConfig};
use localwayback_core::db;
use localwayback_git::{GitService, GitSettings, mirror::Mirror, store};
use localwayback_storage::StorageRouter;
use serde_json::{Value, json};
use sqlx::AnyPool;
use tokio::io::AsyncReadExt;

struct Env {
    _dir: tempfile::TempDir,
    pool: AnyPool,
    router: Arc<StorageRouter>,
    service: GitService,
    data_dir: PathBuf,
}

fn git_bin() -> PathBuf {
    if let Ok(path) = std::env::var("GIT_BIN") {
        return PathBuf::from(path);
    }
    let output = Command::new("which")
        .arg("git")
        .output()
        .expect("which git");
    PathBuf::from(String::from_utf8_lossy(&output.stdout).trim())
}

/// Fixture repositories are local paths, so the shared environment opts in to
/// `git.allow_local`; `default_policy_*` tests below use the shipped defaults.
async fn env(api_base: Option<String>) -> Env {
    env_with(api_base, true).await
}

async fn env_with(api_base: Option<String>, allow_local: bool) -> Env {
    env_full(api_base, allow_local, None).await
}

async fn env_full(api_base: Option<String>, allow_local: bool, token: Option<&str>) -> Env {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config::default();
    config.database.url = format!("sqlite://{}", dir.path().join("db.sqlite").display());
    config.database.max_connections = 2;
    config.storage.data_dir = dir.path().join("data");
    config.storage.tiers = vec![TierConfig {
        name: "hot".into(),
        backend: "local".into(),
        role: "hot".into(),
        priority: 10,
        root: Some(dir.path().join("hot")),
        ..TierConfig::default()
    }];
    config.git.binary = git_bin();
    config.git.max_attachment_bytes = 64;
    config.git.allow_local = allow_local;
    if let Some(base) = api_base {
        config.git.github_api_base = base;
    }
    std::fs::create_dir_all(&config.storage.data_dir).expect("data dir");
    let pool = db::connect(&config.database).await.expect("db");
    db::migrate(&pool).await.expect("migrate");
    let router = Arc::new(
        StorageRouter::new(&config.storage, pool.clone(), None)
            .await
            .expect("router"),
    );
    let mut settings = GitSettings::from_config(&config);
    settings.token = token.map(str::to_string);
    let service = GitService::new(
        pool.clone(),
        router.clone(),
        config.storage.data_dir.clone(),
        settings,
    );
    Env {
        _dir: dir,
        pool,
        router,
        service,
        data_dir: config.storage.data_dir,
    }
}

fn run(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new(git_bin())
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .expect("git");
    assert!(
        output.status.success(),
        "git {:?}: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn fixture_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("repo");
    let path = dir.path();
    run(path, &["init", "--initial-branch=main"]);
    run(path, &["config", "user.email", "archivist@example.invalid"]);
    run(path, &["config", "user.name", "Archivist"]);
    std::fs::write(path.join("README.md"), "# Fixture\n").unwrap();
    run(path, &["add", "."]);
    run(path, &["commit", "-m", "Initial commit"]);
    std::fs::write(path.join("main.rs"), "fn main() {}\n").unwrap();
    run(path, &["add", "."]);
    run(path, &["commit", "-m", "Add main"]);
    run(path, &["tag", "-a", "v1.0.0", "-m", "v1.0.0"]);
    dir
}

async fn read_blob(router: &StorageRouter, hash: &str) -> Vec<u8> {
    let mut reader = router.get(hash, None).await.expect("get blob");
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await.expect("read blob");
    bytes
}

#[tokio::test]
async fn service_lists_folders_and_reads_files_from_the_mirrored_head() {
    let env = env(None).await;
    let repo_dir = fixture_repo();
    std::fs::create_dir_all(repo_dir.path().join("docs")).unwrap();
    std::fs::write(repo_dir.path().join("docs/guide.md"), "# Guide\n").unwrap();
    run(repo_dir.path(), &["add", "."]);
    run(repo_dir.path(), &["commit", "-m", "Add guide"]);

    let (repo_id, _) = env
        .service
        .add_repository(repo_dir.path().to_str().unwrap(), "fixtures")
        .await
        .expect("add");
    env.service.sync_repo(&repo_id).await.expect("sync");

    let root = env.service.list_dir(&repo_id, "").await.expect("root");
    assert!(root.iter().any(|entry| entry.name == "docs" && entry.dir));
    assert!(
        root.iter()
            .any(|entry| entry.name == "README.md" && !entry.dir)
    );

    let docs = env.service.list_dir(&repo_id, "docs").await.expect("docs");
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].name, "guide.md");
    assert!(!docs[0].dir);

    let file = env
        .service
        .read_file(&repo_id, "docs/guide.md", 1024)
        .await
        .expect("file");
    assert_eq!(file.text, "# Guide");
    assert!(!file.binary && !file.truncated);

    let too_small = env
        .service
        .read_file(&repo_id, "docs/guide.md", 2)
        .await
        .expect("size check");
    assert!(too_small.truncated);
    assert!(too_small.text.is_empty());

    assert!(env.service.list_dir(&repo_id, "../").await.is_err());
}

/// `storage.data_dir` defaults to `./data`, and git runs inside the mirror.
#[tokio::test]
async fn bundle_accepts_a_relative_path() {
    let repo_dir = fixture_repo();
    let here = tempfile::tempdir_in(".").expect("dir beside the crate");
    let relative = Path::new(here.path().file_name().expect("name")).join("snapshot.bundle");
    assert!(relative.is_relative());

    Mirror::new(git_bin())
        .bundle(&repo_dir.path().join(".git"), &relative)
        .await
        .expect("bundle");
    assert!(here.path().join("snapshot.bundle").exists());
}

#[tokio::test]
async fn mirror_bundle_restores_identical_refs_and_second_sync_is_noop() {
    let env = env(None).await;
    let repo_dir = fixture_repo();
    let (repo_id, created) = env
        .service
        .add_repository(repo_dir.path().to_str().unwrap(), "fixtures")
        .await
        .expect("add");
    assert!(created);

    let first = env.service.sync_repo(&repo_id).await.expect("first sync");
    assert!(first.changed);
    let bundle = first.bundle_blob_hash.expect("bundle blob");
    let snapshots = store::snapshots(&env.pool, &repo_id).await.unwrap();
    assert_eq!(snapshots.len(), 1);

    let bare = env.data_dir.join("git").join(format!("{repo_id}.git"));
    assert!(bare.join("HEAD").exists(), "bare mirror kept on disk");

    let restore_dir = tempfile::tempdir().expect("restore");
    let bundle_path = restore_dir.path().join("snapshot.bundle");
    let bytes = read_blob(&env.router, &bundle).await;
    std::fs::write(&bundle_path, bytes).unwrap();
    let restored = restore_dir.path().join("restored");
    run(
        restore_dir.path(),
        &[
            "clone",
            "--mirror",
            bundle_path.to_str().unwrap(),
            restored.to_str().unwrap(),
        ],
    );
    let mirror = Mirror::new(git_bin());
    let original_refs = mirror.all_revisions(&bare).await.expect("original refs");
    let restored_refs = mirror
        .all_revisions(&restored)
        .await
        .expect("restored refs");
    assert_eq!(original_refs, restored_refs);

    let second = env.service.sync_repo(&repo_id).await.expect("second sync");
    assert!(!second.changed, "same head must not upload a new bundle");
    assert_eq!(
        store::snapshots(&env.pool, &repo_id).await.unwrap().len(),
        1
    );
}

#[tokio::test]
async fn force_push_creates_new_snapshot_and_keeps_old_history() {
    let env = env(None).await;
    let repo_dir = fixture_repo();
    let (repo_id, _) = env
        .service
        .add_repository(repo_dir.path().to_str().unwrap(), "fixtures")
        .await
        .unwrap();
    let first = env.service.sync_repo(&repo_id).await.unwrap();
    assert!(first.changed);

    std::fs::write(
        repo_dir.path().join("main.rs"),
        "fn main() { println!(\"rewritten\"); }\n",
    )
    .unwrap();
    run(repo_dir.path(), &["add", "."]);
    run(repo_dir.path(), &["commit", "--amend", "--no-edit"]);

    let second = env.service.sync_repo(&repo_id).await.unwrap();
    assert!(second.changed);
    assert_ne!(first.head_sha, second.head_sha);
    let snapshots = store::snapshots(&env.pool, &repo_id).await.unwrap();
    assert_eq!(snapshots.len(), 2);
    assert!(
        snapshots
            .iter()
            .any(|snapshot| snapshot.head_sha == first.head_sha),
        "old head retained"
    );
    let rewritten = snapshots
        .iter()
        .find(|snapshot| snapshot.head_sha == second.head_sha)
        .unwrap()
        .rewritten_history;
    assert_eq!(rewritten, 1);
    assert!(
        snapshots
            .iter()
            .all(|snapshot| snapshot.bundle_blob_hash.is_some())
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Issue,
    Empty,
    BigAttachment,
}

#[derive(Clone)]
struct Mock {
    phase: Arc<Mutex<Phase>>,
    etag: bool,
    base: String,
}

fn issue_payload(base: &str, with_attachment: bool) -> Value {
    let body = if with_attachment {
        format!("Screenshot: [file]({base}/user-attachments/assets/big)")
    } else {
        "First paragraph.\n\nSecond paragraph.".to_string()
    };
    json!({
        "id": 1001,
        "number": 1,
        "title": "Imposition order is wrong",
        "body": body,
        "state": "open",
        "user": { "login": "tomasz-r" },
        "labels": [ { "name": "bug" }, { "name": "pdf" } ],
        "milestone": { "title": "0.6" },
        "created_at": "2026-10-01T10:00:00Z",
        "updated_at": "2026-10-02T11:30:00Z",
        "closed_at": null,
        "comments": 2
    })
}

async fn mock_issues(State(mock): State<Mock>, headers: HeaderMap) -> Response {
    let phase = *mock.phase.lock().unwrap();
    if mock.etag
        && headers
            .get(header::IF_NONE_MATCH)
            .and_then(|value| value.to_str().ok())
            == Some("\"v1\"")
    {
        return StatusCode::NOT_MODIFIED.into_response();
    }
    let body = match phase {
        Phase::Issue => json!([issue_payload(&mock.base, false)]),
        Phase::BigAttachment => json!([issue_payload(&mock.base, true)]),
        Phase::Empty => json!([]),
    };
    let mut response = Json(body).into_response();
    if mock.etag {
        response
            .headers_mut()
            .insert(header::ETAG, "\"v1\"".parse().unwrap());
    }
    response
}

async fn mock_issue(
    State(mock): State<Mock>,
    axum::extract::Path(number): axum::extract::Path<i64>,
) -> Response {
    if *mock.phase.lock().unwrap() == Phase::Empty || number != 1 {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(issue_payload(&mock.base, false)).into_response()
}

async fn mock_comments(State(mock): State<Mock>) -> Response {
    if *mock.phase.lock().unwrap() == Phase::Empty {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(json!([
        {
            "id": 21,
            "user": { "login": "jlin" },
            "body": "Confirmed on a 12 page zine.",
            "created_at": "2026-10-02T09:00:00Z"
        },
        {
            "id": 22,
            "user": { "login": "mrk-dev" },
            "body": "Fixed in #47.",
            "created_at": "2026-10-02T11:30:00Z"
        }
    ]))
    .into_response()
}

async fn mock_attachment() -> Response {
    (StatusCode::OK, "x".repeat(128)).into_response()
}

async fn mock_server(phase: Phase, etag: bool) -> (String, Arc<Mutex<Phase>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let phase = Arc::new(Mutex::new(phase));
    let mock = Mock {
        phase: phase.clone(),
        etag,
        base: base.clone(),
    };
    let app = Router::new()
        .route("/repos/acme/widgets/issues", get(mock_issues))
        .route("/repos/acme/widgets/issues/{number}", get(mock_issue))
        .route(
            "/repos/acme/widgets/issues/{number}/comments",
            get(mock_comments),
        )
        .route("/user-attachments/assets/big", get(mock_attachment))
        .with_state(mock);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (base, phase)
}

#[tokio::test]
async fn github_issue_and_comments_are_ordered_and_etag_prevents_duplicates() {
    let (base, _phase) = mock_server(Phase::Issue, true).await;
    let env = env(Some(base.clone())).await;
    let (repo_id, _) = env
        .service
        .add_repository("https://github.com/acme/widgets", "gh")
        .await
        .unwrap();
    let first = env
        .service
        .sync_threads(&repo_id, None)
        .await
        .expect("sync");
    assert_eq!(first.fetched, 1);
    assert!(!first.not_modified);

    let thread = store::thread_by_number(&env.pool, &repo_id, "issue", 1)
        .await
        .unwrap()
        .expect("thread");
    assert_eq!(thread.title, "Imposition order is wrong");
    assert_eq!(thread.author.as_deref(), Some("tomasz-r"));
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&thread.labels_json).unwrap(),
        vec!["bug", "pdf"]
    );
    assert_eq!(thread.milestone.as_deref(), Some("0.6"));
    assert_eq!(
        thread.created_at_upstream,
        Some(1_790_848_800_000),
        "2026-10-01T10:00:00Z"
    );

    let events = store::thread_events(&env.pool, &thread.id).await.unwrap();
    let kinds: Vec<&str> = events.iter().map(|event| event.kind.as_str()).collect();
    assert_eq!(kinds, vec!["body", "comment", "comment"]);
    assert_eq!(events[0].ordinal, 0);
    assert!(events[1].created_at_upstream < events[2].created_at_upstream);
    assert_eq!(events[1].author.as_deref(), Some("jlin"));

    let second = env
        .service
        .sync_threads(&repo_id, None)
        .await
        .expect("sync");
    assert!(second.not_modified);
    assert_eq!(
        store::thread_events(&env.pool, &thread.id)
            .await
            .unwrap()
            .len(),
        3
    );
}

#[tokio::test]
async fn vanished_issue_is_kept_and_flagged() {
    let (base, phase) = mock_server(Phase::Issue, false).await;
    let env = env(Some(base)).await;
    let (repo_id, _) = env
        .service
        .add_repository("https://github.com/acme/widgets", "gh")
        .await
        .unwrap();
    env.service
        .sync_threads(&repo_id, None)
        .await
        .expect("first");
    let thread = store::thread_by_number(&env.pool, &repo_id, "issue", 1)
        .await
        .unwrap()
        .expect("thread");

    *phase.lock().unwrap() = Phase::Empty;
    let second = env
        .service
        .sync_threads(&repo_id, None)
        .await
        .expect("second");
    assert_eq!(second.vanished, 1);
    let kept = store::thread_by_number(&env.pool, &repo_id, "issue", 1)
        .await
        .unwrap()
        .expect("thread kept");
    assert_eq!(kept.vanished_upstream, 1);
    assert_eq!(kept.title, thread.title);
    assert_eq!(
        store::thread_events(&env.pool, &kept.id)
            .await
            .unwrap()
            .len(),
        3
    );
}

#[tokio::test]
async fn oversized_attachment_is_skipped_with_reason() {
    let (base, _phase) = mock_server(Phase::BigAttachment, false).await;
    let env = env(Some(base)).await;
    let (repo_id, _) = env
        .service
        .add_repository("https://github.com/acme/widgets", "gh")
        .await
        .unwrap();
    let outcome = env
        .service
        .sync_threads(&repo_id, None)
        .await
        .expect("sync");
    assert_eq!(outcome.attachments_skipped, 1);
    assert_eq!(outcome.attachments_archived, 0);
    let thread = store::thread_by_number(&env.pool, &repo_id, "issue", 1)
        .await
        .unwrap()
        .expect("thread");
    let attachments = store::thread_attachments(&env.pool, &thread.id)
        .await
        .unwrap();
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0].status, "skipped");
    assert!(
        attachments[0]
            .skip_reason
            .as_deref()
            .unwrap_or_default()
            .contains("over"),
        "{:?}",
        attachments[0].skip_reason
    );
    assert!(attachments[0].blob_hash.is_none());
}

#[derive(Clone)]
struct ReleaseMock {
    body: Arc<Mutex<Value>>,
    requests: Arc<AtomicUsize>,
    etag: bool,
}

async fn mock_releases(State(mock): State<ReleaseMock>, headers: HeaderMap) -> Response {
    mock.requests.fetch_add(1, Ordering::SeqCst);
    if mock.etag
        && headers
            .get(header::IF_NONE_MATCH)
            .and_then(|value| value.to_str().ok())
            == Some("\"rel-1\"")
    {
        return StatusCode::NOT_MODIFIED.into_response();
    }
    let body = mock.body.lock().unwrap().clone();
    let mut response = Json(body).into_response();
    if mock.etag {
        response
            .headers_mut()
            .insert(header::ETAG, "\"rel-1\"".parse().unwrap());
    }
    response
}

async fn release_server(body: Value, etag: bool) -> (String, Arc<Mutex<Value>>, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let body = Arc::new(Mutex::new(body));
    let requests = Arc::new(AtomicUsize::new(0));
    let mock = ReleaseMock {
        body: body.clone(),
        requests: requests.clone(),
        etag,
    };
    let app = Router::new()
        .route("/repos/acme/widgets/releases", get(mock_releases))
        .with_state(mock);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (base, body, requests)
}

fn release_payload(id: i64, name: &str, body: &str) -> Value {
    json!([{
        "id": id,
        "tag_name": name,
        "name": name,
        "body": body,
        "draft": false,
        "prerelease": false,
        "author": { "login": "octocat" },
        "created_at": "2026-01-01T00:00:00Z",
        "published_at": "2026-01-02T00:00:00Z",
        "assets": [{
            "name": "widgets.tar.gz",
            "size": 128,
            "content_type": "application/gzip",
            "browser_download_url": "https://github.com/acme/widgets/releases/download/v1/widgets.tar.gz"
        }]
    }])
}

async fn enable_source_options(env: &Env, repo_id: &str, options: &str) {
    let repo = store::get_repo(&env.pool, repo_id)
        .await
        .expect("repo")
        .expect("repo row");
    localwayback_core::db::query("UPDATE git_sources SET options_json = ? WHERE id = ?")
        .bind(options)
        .bind(&repo.source_id)
        .execute(&env.pool)
        .await
        .expect("options");
}

#[tokio::test]
async fn releases_are_opt_in_upserted_and_flagged_when_vanished() {
    let (base, body, requests) =
        release_server(release_payload(5001, "v1.0.0", "Notes"), false).await;
    let env = env(Some(base)).await;
    let (repo_id, _) = env
        .service
        .add_repository("https://github.com/acme/widgets", "gh")
        .await
        .unwrap();

    // The shipped options leave releases off: no HTTP request at all.
    let outcome = env.service.sync_releases(&repo_id).await.expect("disabled");
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    assert_eq!(outcome.fetched, 0);
    assert!(
        store::threads(&env.pool, &repo_id, "release")
            .await
            .unwrap()
            .is_empty()
    );

    enable_source_options(&env, &repo_id, r#"{"include_releases":true}"#).await;
    let first = env.service.sync_releases(&repo_id).await.expect("sync");
    assert_eq!(first.fetched, 1);
    assert_eq!(first.attachments_skipped, 1, "asset over the 64 byte cap");
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    let thread = store::thread_by_number(&env.pool, &repo_id, "release", 5001)
        .await
        .unwrap()
        .expect("release row");
    assert_eq!(thread.title, "v1.0.0");
    assert_eq!(thread.state.as_deref(), Some("published"));
    assert_eq!(thread.author.as_deref(), Some("octocat"));
    let assets = store::thread_attachments(&env.pool, &thread.id)
        .await
        .unwrap();
    assert_eq!(assets.len(), 1);
    assert_eq!(assets[0].status, "skipped");
    assert_eq!(assets[0].filename, "widgets.tar.gz");
    assert!(assets[0].blob_hash.is_none());

    *body.lock().unwrap() = release_payload(5001, "v1.0.0", "Updated notes");
    let second = env.service.sync_releases(&repo_id).await.expect("update");
    assert_eq!(second.fetched, 1);
    let updated = store::thread_by_number(&env.pool, &repo_id, "release", 5001)
        .await
        .unwrap()
        .expect("release row");
    assert_eq!(updated.body_md.as_deref(), Some("Updated notes"));
    assert_eq!(
        store::threads(&env.pool, &repo_id, "release")
            .await
            .unwrap()
            .len(),
        1
    );

    *body.lock().unwrap() = json!([]);
    let third = env.service.sync_releases(&repo_id).await.expect("vanish");
    assert_eq!(third.vanished, 1);
    let vanished = store::thread_by_number(&env.pool, &repo_id, "release", 5001)
        .await
        .unwrap()
        .expect("kept release");
    assert_eq!(vanished.vanished_upstream, 1);
    assert_eq!(vanished.title, "v1.0.0");
}

#[tokio::test]
async fn release_etag_prevents_a_second_payload() {
    let (base, _body, requests) =
        release_server(release_payload(5002, "v2.0.0", "Notes"), true).await;
    let env = env(Some(base)).await;
    let (repo_id, _) = env
        .service
        .add_repository("https://github.com/acme/widgets", "gh")
        .await
        .unwrap();
    enable_source_options(&env, &repo_id, r#"{"include_releases":true}"#).await;
    env.service.sync_releases(&repo_id).await.expect("first");
    let second = env.service.sync_releases(&repo_id).await.expect("second");
    assert!(second.not_modified);
    assert_eq!(requests.load(Ordering::SeqCst), 2);
}

fn fixture_wiki(base: &Path) -> (PathBuf, PathBuf) {
    let work = base.join("wikisrc");
    std::fs::create_dir_all(&work).expect("wiki work");
    run(&work, &["init", "--initial-branch=main"]);
    run(
        &work,
        &["config", "user.email", "archivist@example.invalid"],
    );
    run(&work, &["config", "user.name", "Archivist"]);
    std::fs::write(work.join("Home.md"), "# Home\n\nWelcome.\n").unwrap();
    std::fs::write(work.join("Installation.md"), "# Install\n\nRun it.\n").unwrap();
    std::fs::write(work.join("_Sidebar.md"), "- navigation\n").unwrap();
    run(&work, &["add", "."]);
    run(&work, &["commit", "-m", "wiki pages"]);
    let bare = base.join("repo.wiki.git");
    run(
        base,
        &[
            "clone",
            "--bare",
            work.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    (work, bare)
}

#[tokio::test]
async fn wiki_pages_are_indexed_with_stable_numbers_and_a_missing_wiki_is_harmless() {
    let base = tempfile::tempdir().expect("base");
    let (work, bare) = fixture_wiki(base.path());
    let env = env(None).await;
    let (repo_id, _) = env
        .service
        .add_repository(base.path().join("repo").to_str().unwrap(), "fixtures")
        .await
        .unwrap();
    enable_source_options(&env, &repo_id, r#"{"include_wiki":true}"#).await;

    let first = env.service.sync_wiki(&repo_id).await.expect("wiki");
    assert!(first.available);
    assert_eq!(first.pages, 2, "top-level .md pages, no _Sidebar");
    let home = store::wiki_page_by_slug(&env.pool, &repo_id, "home")
        .await
        .unwrap()
        .expect("home page");
    assert_eq!(home.title, "Home");
    assert!(
        home.body_md
            .as_deref()
            .unwrap_or_default()
            .contains("Welcome")
    );
    let home_number = home.number;

    std::fs::write(work.join("Zzz.md"), "# Last\n").unwrap();
    run(&work, &["add", "."]);
    run(&work, &["commit", "-m", "add page"]);
    run(&work, &["push", bare.to_str().unwrap(), "main"]);
    let second = env.service.sync_wiki(&repo_id).await.expect("wiki again");
    assert_eq!(second.pages, 3);
    let still_home = store::wiki_page_by_slug(&env.pool, &repo_id, "home")
        .await
        .unwrap()
        .expect("home page");
    assert_eq!(
        still_home.number, home_number,
        "page numbering must be stable"
    );

    // A repository with no wiki is recorded and does not fail.
    let missing = env
        .service
        .add_repository(base.path().join("no-wiki").to_str().unwrap(), "fixtures")
        .await
        .unwrap();
    enable_source_options(&env, &missing.0, r#"{"include_wiki":true}"#).await;
    let outcome = env
        .service
        .sync_wiki(&missing.0)
        .await
        .expect("missing wiki");
    assert!(!outcome.available);
    assert!(outcome.missing_reason.is_some());
    let state = store::sync_state(&env.pool, &missing.0, "wiki")
        .await
        .unwrap();
    assert_eq!(state.last_status.as_deref(), Some("missing"));
}

#[test]
fn wiki_numbers_and_slugs_are_deterministic() {
    assert_eq!(
        localwayback_git::stable_local_number("Home"),
        localwayback_git::stable_local_number("Home")
    );
    assert!(localwayback_git::stable_local_number("Home") > 0);
    assert_ne!(
        localwayback_git::stable_local_number("Home"),
        localwayback_git::stable_local_number("Installation")
    );
    assert_eq!(
        localwayback_git::wiki_slug("Scanning workflow"),
        "scanning-workflow"
    );
    assert_eq!(
        localwayback_git::wiki_slug("Licensing FAQ"),
        "licensing-faq"
    );
}

#[test]
fn repo_url_parser_handles_https_ssh_and_paths() {
    assert_eq!(
        localwayback_git::parse_repo_url("https://github.com/acme/widgets.git"),
        Some(("acme".into(), "widgets".into()))
    );
    assert_eq!(
        localwayback_git::parse_repo_url("git@github.com:acme/widgets.git"),
        Some(("acme".into(), "widgets".into()))
    );
    // Local paths parse only when the policy allows them.
    assert_eq!(
        localwayback_git::parse_repo_url("/srv/git/acme/widgets"),
        None
    );
    let local = localwayback_git::GitPolicy::new(&["https".to_string()], true);
    assert_eq!(
        localwayback_git::parse_repo_url_with("/srv/git/acme/widgets", &local),
        Some(("acme".into(), "widgets".into()))
    );
}

#[tokio::test]
async fn default_policy_refuses_local_paths_file_urls_helpers_and_options() {
    let env = env_with(None, false).await;
    let repo_dir = fixture_repo();
    let path = repo_dir.path().to_str().unwrap().to_string();
    for url in [
        path.clone(),
        format!("file://{path}"),
        "ext::sh -c touch /tmp/lw-pwned".to_string(),
        "--upload-pack=touch /tmp/lw-pwned".to_string(),
    ] {
        let err = env
            .service
            .add_repository(&url, "fixtures")
            .await
            .expect_err(&url);
        assert!(
            matches!(
                err,
                localwayback_git::GitError::ProtocolNotAllowed(_)
                    | localwayback_git::GitError::InvalidReference(_)
            ),
            "{url}: {err}"
        );
    }
    assert!(
        std::fs::read_dir(env.data_dir.join("git")).is_err()
            || std::fs::read_dir(env.data_dir.join("git")).unwrap().count() == 0,
        "nothing was cloned"
    );
}

#[tokio::test]
async fn sync_rechecks_policy_for_rows_registered_earlier() {
    // A repository row created while local paths were allowed must not sync
    // after the operator turns `allow_local` back off.
    let permissive = env_with(None, true).await;
    let repo_dir = fixture_repo();
    let (repo_id, _) = permissive
        .service
        .add_repository(repo_dir.path().to_str().unwrap(), "fixtures")
        .await
        .expect("add");
    let strict = GitService::new(
        permissive.pool.clone(),
        permissive.router.clone(),
        permissive.data_dir.clone(),
        {
            let mut config = Config::default();
            config.git.binary = git_bin();
            GitSettings::from_config(&config)
        },
    );
    let err = strict.sync_repo(&repo_id).await.expect_err("refused");
    assert!(
        matches!(err, localwayback_git::GitError::ProtocolNotAllowed(_)),
        "{err}"
    );
    assert!(
        !permissive
            .data_dir
            .join("git")
            .join(format!("{repo_id}.git"))
            .join("HEAD")
            .exists()
    );
}

#[tokio::test]
async fn git_allow_protocol_blocks_local_clone_even_when_called_directly() {
    let env = env_with(None, false).await;
    let repo_dir = fixture_repo();
    let target = env.data_dir.join("direct.git");
    let mirror = Mirror::new(git_bin());
    let err = mirror
        .sync(repo_dir.path().to_str().unwrap(), &target)
        .await
        .expect_err("mirror policy");
    assert!(
        matches!(err, localwayback_git::GitError::ProtocolNotAllowed(_)),
        "{err}"
    );
    assert!(!target.exists());
}

#[allow(dead_code)]
// ------------------------------------------------------------ discussions
#[derive(Clone)]
struct GraphqlMock {
    nodes: Arc<Mutex<Vec<Value>>>,
    requests: Arc<AtomicUsize>,
    auth: Arc<Mutex<Vec<String>>>,
    page_size: usize,
    status: StatusCode,
    enabled: bool,
}

async fn mock_graphql(
    State(mock): State<GraphqlMock>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    mock.requests.fetch_add(1, Ordering::SeqCst);
    mock.auth.lock().unwrap().push(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string(),
    );
    assert!(
        request["query"]
            .as_str()
            .is_some_and(|query| query.contains("discussions(first:100")),
        "query must page 100 discussions at a time"
    );
    if mock.status != StatusCode::OK {
        return (mock.status, Json(json!({ "message": "Bad credentials" }))).into_response();
    }
    if !mock.enabled {
        return Json(json!({ "data": { "repository": { "hasDiscussionsEnabled": false,
            "discussions": { "pageInfo": { "hasNextPage": false, "endCursor": null }, "nodes": [] } } } }))
        .into_response();
    }
    let offset: usize = request["variables"]["after"]
        .as_str()
        .and_then(|cursor| cursor.parse().ok())
        .unwrap_or(0);
    let nodes = mock.nodes.lock().unwrap().clone();
    let end = (offset + mock.page_size).min(nodes.len());
    let page: Vec<Value> = nodes[offset.min(end)..end].to_vec();
    let has_next = end < nodes.len();
    Json(json!({ "data": { "repository": {
        "hasDiscussionsEnabled": true,
        "discussions": {
            "pageInfo": { "hasNextPage": has_next, "endCursor": end.to_string() },
            "nodes": page,
        }
    } } }))
    .into_response()
}

struct Graphql {
    base: String,
    nodes: Arc<Mutex<Vec<Value>>>,
    requests: Arc<AtomicUsize>,
    auth: Arc<Mutex<Vec<String>>>,
}

async fn graphql_server(nodes: Vec<Value>, status: StatusCode, enabled: bool) -> Graphql {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let nodes = Arc::new(Mutex::new(nodes));
    let requests = Arc::new(AtomicUsize::new(0));
    let auth = Arc::new(Mutex::new(Vec::new()));
    let mock = GraphqlMock {
        nodes: nodes.clone(),
        requests: requests.clone(),
        auth: auth.clone(),
        page_size: 2,
        status,
        enabled,
    };
    let app = Router::new()
        .route("/graphql", axum::routing::post(mock_graphql))
        .with_state(mock);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Graphql {
        base,
        nodes,
        requests,
        auth,
    }
}

fn discussion_node(number: i64, title: &str, body: &str, comments: &[(&str, &str)]) -> Value {
    json!({
        "id": format!("D_node_{number}"),
        "number": number,
        "title": title,
        "body": body,
        "createdAt": "2026-01-01T00:00:00Z",
        "updatedAt": "2026-01-02T00:00:00Z",
        "closed": false,
        "closedAt": null,
        "author": { "login": "octocat" },
        "category": { "name": "Ideas", "emoji": ":bulb:" },
        "comments": {
            "totalCount": comments.len(),
            "pageInfo": { "hasNextPage": false, "endCursor": null },
            "nodes": comments.iter().enumerate().map(|(index, (id, text))| json!({
                "id": id,
                "body": text,
                "createdAt": format!("2026-01-03T00:00:0{index}Z"),
                "author": { "login": "hubot" },
            })).collect::<Vec<_>>(),
        }
    })
}

fn three_discussions() -> Vec<Value> {
    vec![
        discussion_node(3, "Third", "c", &[]),
        discussion_node(2, "Second", "b", &[("DC_2a", "one"), ("DC_2b", "two")]),
        discussion_node(1, "First", "a", &[("DC_1a", "only")]),
    ]
}

async fn discussions_env(server: &Graphql, token: Option<&str>) -> (Env, String) {
    let env = env_full(Some(server.base.clone()), true, token).await;
    let (repo_id, _) = env
        .service
        .add_repository("https://github.com/acme/widgets", "gh")
        .await
        .unwrap();
    (env, repo_id)
}

#[tokio::test]
async fn discussions_flag_off_makes_zero_requests() {
    let server = graphql_server(three_discussions(), StatusCode::OK, true).await;
    let (env, repo_id) = discussions_env(&server, Some("tok")).await;

    let outcome = env.service.sync_discussions(&repo_id).await.expect("off");
    assert_eq!(server.requests.load(Ordering::SeqCst), 0);
    assert_eq!(outcome.fetched, 0);
    assert!(outcome.skipped.is_some());
    assert!(
        store::threads(&env.pool, &repo_id, "discussion")
            .await
            .unwrap()
            .is_empty()
    );
    let state = store::sync_state(&env.pool, &repo_id, "discussions")
        .await
        .unwrap();
    assert_eq!(state.last_status.as_deref(), Some("disabled"));
}

#[tokio::test]
async fn discussions_are_stored_with_comments_and_paged() {
    let server = graphql_server(three_discussions(), StatusCode::OK, true).await;
    let (env, repo_id) = discussions_env(&server, Some("secret-token")).await;
    enable_source_options(&env, &repo_id, r#"{"include_discussions":true}"#).await;

    let outcome = env.service.sync_discussions(&repo_id).await.expect("sync");
    assert_eq!(outcome.fetched, 3);
    assert_eq!(outcome.updated, 3);
    assert_eq!(outcome.skipped, None);
    assert_eq!(
        server.requests.load(Ordering::SeqCst),
        2,
        "page size 2 means two GraphQL pages for three discussions"
    );
    assert!(
        server
            .auth
            .lock()
            .unwrap()
            .iter()
            .all(|value| value == "Bearer secret-token")
    );

    let second = store::thread_by_number(&env.pool, &repo_id, "discussion", 2)
        .await
        .unwrap()
        .expect("discussion 2");
    assert_eq!(second.title, "Second");
    assert_eq!(second.external_id.as_deref(), Some("D_node_2"));
    assert_eq!(second.state.as_deref(), Some("open"));
    assert_eq!(second.author.as_deref(), Some("octocat"));
    assert_eq!(second.comment_count, 2);
    assert_eq!(second.labels_json, r#"["Ideas"]"#);
    assert!(second.updated_at_upstream.is_some());
    let raw: Value = serde_json::from_str(second.raw_json.as_deref().unwrap()).unwrap();
    assert_eq!(raw["id"], "D_node_2");
    assert_eq!(raw["comments"]["totalCount"], 2);

    let events = store::thread_events(&env.pool, &second.id).await.unwrap();
    assert_eq!(events.len(), 3, "opening post plus two comments");
    assert_eq!(events[0].kind, "body");
    assert_eq!(events[1].kind, "comment");
    assert_eq!(events[1].body_md.as_deref(), Some("one"));
    assert_eq!(events[1].author.as_deref(), Some("hubot"));
    assert_eq!(events[2].body_md.as_deref(), Some("two"));

    let third = store::thread_by_number(&env.pool, &repo_id, "discussion", 3)
        .await
        .unwrap()
        .expect("discussion 3");
    assert_eq!(third.comment_count, 0);
    let state = store::sync_state(&env.pool, &repo_id, "discussions")
        .await
        .unwrap();
    assert_eq!(state.last_status.as_deref(), Some("ok"));
}

#[tokio::test]
async fn discussions_update_in_place_and_vanished_ones_are_kept_and_flagged() {
    let server = graphql_server(three_discussions(), StatusCode::OK, true).await;
    let (env, repo_id) = discussions_env(&server, Some("tok")).await;
    enable_source_options(&env, &repo_id, r#"{"include_discussions":true}"#).await;
    env.service.sync_discussions(&repo_id).await.expect("first");

    {
        let mut nodes = server.nodes.lock().unwrap();
        nodes.clear();
        nodes.push(discussion_node(
            2,
            "Second, edited",
            "b2",
            &[("DC_2a", "one"), ("DC_2b", "two"), ("DC_2c", "three")],
        ));
        nodes.push(discussion_node(1, "First", "a", &[("DC_1a", "only")]));
    }
    let outcome = env
        .service
        .sync_discussions(&repo_id)
        .await
        .expect("second");
    assert_eq!(outcome.fetched, 2);
    assert_eq!(outcome.vanished, 1);
    let all = store::threads(&env.pool, &repo_id, "discussion")
        .await
        .unwrap();
    assert_eq!(all.len(), 3, "no row is duplicated or deleted");

    let edited = store::thread_by_number(&env.pool, &repo_id, "discussion", 2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(edited.title, "Second, edited");
    assert_eq!(edited.body_md.as_deref(), Some("b2"));
    assert_eq!(edited.comment_count, 3);
    assert_eq!(
        store::thread_events(&env.pool, &edited.id)
            .await
            .unwrap()
            .len(),
        4
    );

    let gone = store::thread_by_number(&env.pool, &repo_id, "discussion", 3)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(gone.vanished_upstream, 1);
    assert_eq!(gone.title, "Third");

    // It comes back: the flag clears and the row is reused.
    server
        .nodes
        .lock()
        .unwrap()
        .push(discussion_node(3, "Third", "c", &[]));
    env.service.sync_discussions(&repo_id).await.expect("third");
    let back = store::thread_by_number(&env.pool, &repo_id, "discussion", 3)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(back.vanished_upstream, 0);
}

#[tokio::test]
async fn discussions_without_a_token_record_a_skip_and_make_no_request() {
    let server = graphql_server(three_discussions(), StatusCode::OK, true).await;
    let (env, repo_id) = discussions_env(&server, None).await;
    enable_source_options(&env, &repo_id, r#"{"include_discussions":true}"#).await;

    let outcome = env.service.sync_discussions(&repo_id).await.expect("skip");
    assert_eq!(server.requests.load(Ordering::SeqCst), 0);
    let reason = outcome.skipped.expect("skip reason");
    assert!(reason.contains("no token"), "{reason}");
    let state = store::sync_state(&env.pool, &repo_id, "discussions")
        .await
        .unwrap();
    assert_eq!(state.last_status.as_deref(), Some("skipped"));
    assert!(state.last_error.unwrap().contains("no token"));
}

#[tokio::test]
async fn discussions_graphql_401_and_disabled_upstream_are_skips_not_failures() {
    let denied = graphql_server(three_discussions(), StatusCode::UNAUTHORIZED, true).await;
    let (env, repo_id) = discussions_env(&denied, Some("bad")).await;
    enable_source_options(&env, &repo_id, r#"{"include_discussions":true}"#).await;
    let outcome = env
        .service
        .sync_discussions(&repo_id)
        .await
        .expect("401 must not fail");
    assert!(outcome.skipped.as_deref().unwrap().contains("401"));
    assert_eq!(denied.requests.load(Ordering::SeqCst), 1);
    let state = store::sync_state(&env.pool, &repo_id, "discussions")
        .await
        .unwrap();
    assert_eq!(state.last_status.as_deref(), Some("skipped"));

    let off = graphql_server(Vec::new(), StatusCode::OK, false).await;
    let (env, repo_id) = discussions_env(&off, Some("tok")).await;
    enable_source_options(&env, &repo_id, r#"{"include_discussions":true}"#).await;
    let outcome = env.service.sync_discussions(&repo_id).await.expect("off");
    assert!(
        outcome
            .skipped
            .as_deref()
            .unwrap()
            .contains("Discussions disabled")
    );
}

#[tokio::test]
async fn discussions_force_overrides_the_option_for_one_run() {
    let server = graphql_server(three_discussions(), StatusCode::OK, true).await;
    let (env, repo_id) = discussions_env(&server, Some("tok")).await;
    let outcome = env
        .service
        .sync_discussions_with(&repo_id, true)
        .await
        .expect("forced");
    assert_eq!(outcome.fetched, 3);
    // The stored option is untouched, so the scheduled job stays off.
    let again = env.service.sync_discussions(&repo_id).await.unwrap();
    assert!(again.skipped.is_some());
    assert_eq!(server.requests.load(Ordering::SeqCst), 2);
}

#[test]
fn graphql_url_follows_enterprise_rest_root() {
    use localwayback_git::github::GitHubClient;
    assert_eq!(
        GitHubClient::new("https://api.github.com", None, 1).graphql_url(),
        "https://api.github.com/graphql"
    );
    assert_eq!(
        GitHubClient::new("https://ghe.example/api/v3/", None, 1).graphql_url(),
        "https://ghe.example/api/graphql"
    );
}

fn _unused(_: Duration) {}
