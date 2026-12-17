//! Admin API integration tests: job lifecycle, integrity, blob detail and
//! empty-database behaviour.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use localwayback_admin::AdminState;
use localwayback_admin::queries;
use localwayback_core::config::{Config, DatabaseConfig};
use localwayback_core::db;
use localwayback_core::domain::ReplicaState;
use localwayback_core::jobs::JobQueue;
use localwayback_core::jobs::JobRegistry;
use localwayback_core::jobs::runner::execute_job;
use localwayback_core::repos::blobs::{self, NewBlob};
use localwayback_core::repos::items::{self, NewItem};
use localwayback_core::repos::{quarantine, replicas};
use localwayback_storage::StorageRouter;
use serde_json::Value;
use sha2::Digest;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

struct Env {
    _dir: TempDir,
    pool: sqlx::AnyPool,
    queue: Arc<JobQueue>,
    router: Arc<StorageRouter>,
    state: Arc<AdminState>,
}

async fn env() -> Env {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config {
        database: DatabaseConfig {
            url: format!("sqlite://{}", dir.path().join("admin.db").display()),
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
        "admin-test",
        Duration::from_secs(60),
    ));
    let router = Arc::new(
        StorageRouter::new(&config.storage, pool.clone(), Some(queue.clone()))
            .await
            .expect("router"),
    );
    let state = AdminState::new(pool.clone(), Some(queue.clone()), Some(router.clone()));
    Env {
        _dir: dir,
        pool,
        queue,
        router,
        state,
    }
}

fn app(state: Arc<AdminState>) -> Router {
    localwayback_admin::router(state)
}

async fn request(app: &Router, method: &str, uri: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("body");
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

async fn seed_blob(env: &Env, data: &[u8], title: &str) -> String {
    let hash = blake3::hash(data).to_hex().to_string();
    let sha256 = hex::encode(sha2::Sha256::digest(data));
    let now = localwayback_core::ids::now_ms();
    blobs::upsert(
        &env.pool,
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
        &env.pool,
        &hash,
        "hot",
        &format!("blobs/x/{hash}"),
        data.len() as u64,
        now,
    )
    .await
    .expect("replica");
    let item = NewItem {
        primary_blob_hash: Some(hash.clone()),
        size_bytes: Some(data.len() as i64),
        media_kind: Some("text".to_string()),
        ..NewItem::new(title, "upload", "upload")
    };
    items::insert(&env.pool, &item).await.expect("item");
    hash
}

#[tokio::test]
async fn job_lifecycle_retry_cancel_pause_and_audit() {
    let env = env().await;
    let app = app(env.state.clone());

    let retry_id = env
        .queue
        .enqueue("noop", &serde_json::json!({"n": 1}), 0)
        .await
        .expect("enqueue");
    env.queue.fail(&retry_id, "boom").await.expect("fail");

    let (status, json) = request(&app, "GET", "/api/v1/admin/jobs?status=failed").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["jobs"][0]["id"], retry_id);

    let (status, json) = request(
        &app,
        "POST",
        &format!("/api/v1/admin/jobs/{retry_id}/retry"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["status"], "queued");
    assert_eq!(json["changed"], true);

    let (status, json) = request(
        &app,
        "POST",
        &format!("/api/v1/admin/jobs/{retry_id}/retry"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["changed"], false, "retry is idempotent");

    let (status, json) = request(&app, "GET", &format!("/api/v1/admin/jobs/{retry_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["payload"]["n"], 1);
    assert_eq!(json["attempts"], 0);
    assert!(json["timings"]["created_at"].as_i64().unwrap_or(0) > 0);

    let cancel_id = env
        .queue
        .enqueue("noop", &serde_json::json!({}), 0)
        .await
        .expect("enqueue");
    let (status, json) = request(
        &app,
        "POST",
        &format!("/api/v1/admin/jobs/{cancel_id}/cancel"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["status"], "cancelled");
    let (status, json) = request(
        &app,
        "POST",
        &format!("/api/v1/admin/jobs/{cancel_id}/cancel"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["changed"], false);

    let claimed_id = env
        .queue
        .enqueue("pausable", &serde_json::json!({}), 0)
        .await
        .expect("enqueue");
    let (status, json) = request(&app, "POST", "/api/v1/admin/jobs/kinds/pausable/pause").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["concurrency"], 0);
    assert!(
        env.queue
            .claim("pausable", 1)
            .await
            .expect("claim")
            .is_none(),
        "paused kind must not be claimed"
    );
    let (status, json) = request(&app, "POST", "/api/v1/admin/jobs/kinds/pausable/resume").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["concurrency"], 1);
    let claimed = env
        .queue
        .claim("pausable", 1)
        .await
        .expect("claim")
        .expect("job");
    assert_eq!(claimed.id, claimed_id);

    let (status, json) = request(&app, "GET", "/api/v1/admin/audit?action=job.*").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        json["total"].as_i64().unwrap_or(0) >= 4,
        "retry, cancel, pause and resume are audited: {json}"
    );
    let actors: Vec<&str> = json["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry["actor"].as_str())
        .collect();
    assert!(actors.iter().all(|actor| *actor == "admin"), "{actors:?}");
}

#[tokio::test]
async fn retry_clears_dedupe_key_when_another_job_is_active() {
    let env = env().await;
    let app = app(env.state.clone());
    let key = "listing_thumb:item-one:thumb256";
    let (active_id, inserted) = env
        .queue
        .enqueue_deduped(
            "preview_render",
            &serde_json::json!({"item_id": "item-one"}),
            0,
            key,
        )
        .await
        .expect("active");
    assert!(inserted);
    let failed_id = env
        .queue
        .enqueue(
            "preview_render",
            &serde_json::json!({"item_id": "item-two"}),
            0,
        )
        .await
        .expect("failed");
    env.queue.fail(&failed_id, "boom").await.expect("fail");
    localwayback_core::db::query("UPDATE jobs SET dedupe_key = ? WHERE id = ?")
        .bind(key)
        .bind(&failed_id)
        .execute(&env.pool)
        .await
        .expect("failed row shares dedupe key");

    let (status, json) = request(
        &app,
        "POST",
        &format!("/api/v1/admin/jobs/{failed_id}/retry"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "queued");
    let retried = queries::job(&env.pool, &failed_id).await.expect("query");
    assert!(
        retried.dedupe_key.is_none(),
        "retry clears the old dedupe key"
    );
    let active = queries::job(&env.pool, &active_id).await.expect("query");
    assert_eq!(active.status, "queued");
}

#[tokio::test]
async fn integrity_summary_counts_corruption_and_queues_scrub() {
    let env = env().await;
    let app = app(env.state.clone());
    let hash = seed_blob(&env, b"corrupt me", "corrupt.txt").await;
    replicas::set_state(
        &env.pool,
        &hash,
        "hot",
        ReplicaState::Corrupt,
        Some("test corruption"),
        localwayback_core::ids::now_ms(),
    )
    .await
    .expect("corrupt");

    let (status, json) = request(&app, "GET", "/api/v1/admin/integrity/summary").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["corrupt"], 1);
    assert_eq!(json["missing"], 0);

    let (status, json) = request(&app, "POST", "/api/v1/admin/integrity/scrub").await;
    assert_eq!(status, StatusCode::OK);
    let scrub_id = json["job_id"].as_str().expect("job id").to_string();
    let (status, json) = request(&app, "GET", "/api/v1/admin/jobs?kind=scrub_blobs").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["jobs"][0]["id"], scrub_id);

    let quarantine_id = quarantine::insert(
        &env.pool,
        "hot",
        "blobs/aa/bb/unknown",
        "quarantine/2026-12-04/hot/unknown",
        "content hash does not match path",
        Some(12),
        localwayback_core::ids::now_ms(),
    )
    .await
    .expect("quarantine");
    let (status, json) = request(&app, "GET", "/api/v1/admin/integrity/quarantine").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["quarantine"][0]["id"], quarantine_id);

    let now = localwayback_core::ids::now_ms();
    localwayback_core::db::query(
        "INSERT INTO doctor_runs (id, started_at, finished_at, fix, tier_count,
             db_replicas, storage_files, missing_in_storage, adopted, mismatched,
             orphans, quarantined, still_missing, errors)
         VALUES ('run1', ?, ?, 1, 1, 4, 4, 0, 0, 0, 3, 0, 0, 0)",
    )
    .bind(now)
    .bind(now)
    .execute(&env.pool)
    .await
    .expect("doctor row");
    let (status, json) = request(&app, "GET", "/api/v1/admin/integrity/summary").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["orphan_count"], 3);
    assert_eq!(json["last_doctor"]["id"], "run1");

    let (status, json) = request(&app, "GET", "/api/v1/admin/integrity/trash").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["trash"].as_array().map(Vec::len), Some(0));
}

#[tokio::test]
async fn blob_detail_reports_identity_replicas_and_items() {
    let env = env().await;
    let app = app(env.state.clone());
    let hash = seed_blob(&env, b"hello blob", "hello.txt").await;

    let (status, json) = request(&app, "GET", &format!("/api/v1/admin/blobs/{hash}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["blob"]["blake3_hex"], hash);
    assert_eq!(json["blob"]["size_bytes"], 10);
    assert_eq!(json["replicas"][0]["tier"], "hot");
    assert_eq!(json["present_replicas"], 1);
    assert_eq!(json["items"][0]["item"]["title"], "hello.txt");

    let (status, _) = request(&app, "GET", "/api/v1/admin/blobs/ffffffffffff").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn empty_database_returns_no_500s() {
    let env = env().await;
    let app = app(env.state.clone());
    let routes = [
        "/api/v1/admin/jobs",
        "/api/v1/admin/integrity/summary",
        "/api/v1/admin/integrity/quarantine",
        "/api/v1/admin/integrity/trash",
        "/api/v1/admin/storage",
        "/api/v1/admin/audit",
        "/api/v1/admin/stats",
    ];
    for route in routes {
        let (status, body) = request(&app, "GET", route).await;
        assert_ne!(status, StatusCode::INTERNAL_SERVER_ERROR, "{route}: {body}");
        assert_eq!(status, StatusCode::OK, "{route}");
    }
    let (status, _) = request(&app, "GET", "/api/v1/admin/blobs/aaaaaaaa").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = request(&app, "GET", "/api/v1/admin/jobs/does-not-exist").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn disabled_admin_router_is_404() {
    let env = env().await;
    let state = env.state.clone().with_enabled(false);
    let app = app(state);
    let (status, _) = request(&app, "GET", "/api/v1/admin/jobs").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn doctor_job_writes_a_run_row() {
    let env = env().await;
    let mut registry = JobRegistry::new();
    localwayback_admin::register_admin_jobs(&mut registry, env.router.clone());
    let id = env
        .queue
        .enqueue("doctor", &serde_json::json!({"fix": true}), 30)
        .await
        .expect("enqueue");
    let job = env
        .queue
        .claim("doctor", 1)
        .await
        .expect("claim")
        .expect("job");
    let handler = registry.get("doctor").expect("handler");
    execute_job(env.queue.clone(), handler, job, CancellationToken::new()).await;

    let row = env.queue.get(&id).await.expect("get").expect("row");
    assert_eq!(row.status, "succeeded");
    let run = queries::latest_doctor_run(&env.pool)
        .await
        .expect("doctor run")
        .expect("doctor row");
    assert!(run.finished_at.is_some(), "run recorded a finish time");
    assert_eq!(run.tier_count, 1);
    assert_eq!(run.errors, 0);
}

#[tokio::test]
async fn storage_endpoint_reports_tiers_and_probes() {
    let env = env().await;
    let app = app(env.state.clone());
    let (status, json) = request(&app, "GET", "/api/v1/admin/storage").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["tiers"][0]["name"], "hot");
    assert!(json["last_probe"].as_i64().unwrap_or(0) > 0);
    // The probe is a live canary write; under heavy parallel test load it can
    // report unhealthy, which is correct behaviour. The storage crate covers a
    // deterministic healthy probe against a temp tier; here only the shape.
    assert!(json["tiers"][0]["last_probe"]["healthy"].is_boolean());

    let stats = queries::stats(&env.state).await.expect("stats");
    assert_eq!(stats.items, 0);
    assert!(env.router.tier_names().contains(&"hot".to_string()));
}

async fn seed_named_item(env: &Env, title: &str, filename: &str, mime: &str, bytes: i64) -> String {
    let item = NewItem {
        original_filename: Some(filename.to_string()),
        size_bytes: Some(bytes),
        mime: Some(mime.to_string()),
        ..NewItem::new(title, "upload", "upload")
    };
    items::insert(&env.pool, &item).await.expect("item")
}

#[tokio::test]
async fn at_risk_report_is_empty_then_filters_real_rows() {
    let env = env().await;
    let app = app(env.state.clone());

    let (status, empty) = request(&app, "GET", "/api/v1/admin/at-risk").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty["total_items"], 0);
    assert_eq!(empty["matching"], 0);
    assert!(
        empty["items"]
            .as_array()
            .is_some_and(|rows| rows.is_empty())
    );
    assert!(
        empty["formats"]
            .as_array()
            .is_some_and(|rows| rows.is_empty())
    );

    let flash = seed_named_item(
        &env,
        "old animation",
        "intro.swf",
        "application/x-shockwave-flash",
        2048,
    )
    .await;
    seed_named_item(&env, "notes", "notes.txt", "text/plain", 64).await;

    let (status, report) = request(&app, "GET", "/api/v1/admin/at-risk?limit=10").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(report["total_items"], 1);
    assert_eq!(report["total_bytes"], 2048);
    assert_eq!(report["formats"][0]["format_id"], "flash");
    assert_eq!(report["formats"][0]["count"], 1);
    assert_eq!(report["items"][0]["item_id"], flash);
    assert_eq!(report["items"][0]["filename"], "intro.swf");

    let (status, filtered) = request(&app, "GET", "/api/v1/admin/at-risk?format=flash").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(filtered["matching"], 1);
    assert_eq!(filtered["items"][0]["format_id"], "flash");

    let (status, none) = request(&app, "GET", "/api/v1/admin/at-risk?format=quicktime").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(none["matching"], 0);
    assert!(none["items"].as_array().is_some_and(|rows| rows.is_empty()));
    assert_eq!(none["total_items"], 1);
}

#[tokio::test]
async fn notifications_list_and_mark_read() {
    let env = env().await;
    let app = app(env.state.clone());

    let first = localwayback_core::repos::notifications::insert(
        &env.pool,
        "warn",
        "quota_exceeded",
        "quota exceeded",
        Some(&serde_json::json!({"user_id": "u1"})),
    )
    .await
    .expect("first");
    let second = localwayback_core::repos::notifications::insert(
        &env.pool,
        "error",
        "job_failed",
        "job failed",
        None,
    )
    .await
    .expect("second");

    let (status, json) = request(&app, "GET", "/api/v1/admin/notifications").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["unread"], 2);
    assert_eq!(
        json["notifications"].as_array().map(|rows| rows.len()),
        Some(2)
    );

    let body = serde_json::json!({"ids": [first.id]});
    let (status, json) =
        request_with_body(&app, "POST", "/api/v1/admin/notifications", Some(body)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["marked"], 1);
    assert_eq!(json["unread"], 1);

    let body = serde_json::json!({"all": true});
    let (status, json) =
        request_with_body(&app, "POST", "/api/v1/admin/notifications", Some(body)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["marked"], 1);
    assert_eq!(json["unread"], 0);

    let row = localwayback_core::repos::notifications::get(&env.pool, &second.id)
        .await
        .expect("get")
        .expect("row");
    assert!(*row.acknowledged);
}

async fn request_with_body(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    let body = match body {
        Some(value) => {
            builder = builder.header("content-type", "application/json");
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
    let bytes = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn resume_restores_previous_concurrency_from_latest_pause_audit() {
    let env = env().await;
    let app = app(env.state.clone());

    async fn pause_row(env: &Env, kind: &str) {
        localwayback_core::db::query(
            "INSERT INTO job_kind_config (kind, concurrency, updated_at)
             VALUES (?, 0, ?)
             ON CONFLICT (kind) DO UPDATE SET concurrency = 0, updated_at = excluded.updated_at",
        )
        .bind(kind)
        .bind(localwayback_core::ids::now_ms())
        .execute(&env.pool)
        .await
        .expect("pause row");
    }
    async fn pause_audit(env: &Env, kind: &str, detail: &str) {
        localwayback_core::repos::audit::append(
            &env.pool,
            "test",
            "job.pause_kind",
            Some("job_kind"),
            Some(kind),
            Some(detail),
            None,
        )
        .await
        .expect("audit");
    }
    async fn resume(app: &Router, kind: &str) -> (StatusCode, Value) {
        request(
            app,
            "POST",
            &format!("/api/v1/admin/jobs/kinds/{kind}/resume"),
        )
        .await
    }

    pause_row(&env, "no-pause-audit").await;
    let (status, json) = resume(&app, "no-pause-audit").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["concurrency"], 1, "{json}");

    pause_row(&env, "malformed-audit").await;
    pause_audit(&env, "malformed-audit", "{not-json").await;
    let (status, json) = resume(&app, "malformed-audit").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["concurrency"], 1, "{json}");

    pause_row(&env, "zero-from").await;
    pause_audit(&env, "zero-from", r#"{"from":0,"to":0}"#).await;
    let (status, json) = resume(&app, "zero-from").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["concurrency"], 1, "{json}");

    pause_row(&env, "restore-four").await;
    pause_audit(&env, "restore-four", r#"{"from":4,"to":0}"#).await;
    let (status, json) = resume(&app, "restore-four").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["concurrency"], 4, "{json}");
}
