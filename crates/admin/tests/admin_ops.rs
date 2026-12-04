//! Admin operations API: redacted config, log ring, backups and takedowns.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use localwayback_admin::{Actor, AdminState, takedowns};
use localwayback_core::Access;
use localwayback_core::config::{Config, DatabaseConfig, SecretString};
use localwayback_core::db;
use localwayback_core::jobs::JobQueue;
use localwayback_core::repos::audit;
use localwayback_core::repos::blobs::{self, NewBlob};
use localwayback_core::repos::items::{self, NewItem};
use localwayback_core::repos::replicas;
use localwayback_storage::StorageRouter;
use serde_json::Value;
use sha2::Digest;
use tempfile::TempDir;
use tower::ServiceExt;

struct Env {
    _dir: TempDir,
    pool: sqlx::SqlitePool,
    state: Arc<AdminState>,
    data_dir: std::path::PathBuf,
}

async fn env() -> Env {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config {
        database: DatabaseConfig {
            url: format!("sqlite://{}", dir.path().join("ops.db").display()),
            max_connections: 4,
        },
        ..Config::default()
    };
    config.storage.data_dir = dir.path().join("data");
    config.storage.tiers[0].root = Some(dir.path().join("hot"));
    config.storage.tiers[0].access_key = Some(SecretString::new("planted-access-key"));
    config.storage.tiers[0].secret_key = Some(SecretString::new("planted-secret-key"));
    config.validate().expect("config");
    std::fs::create_dir_all(&config.storage.data_dir).expect("data dir");

    let pool = db::connect(&config.database).await.expect("connect");
    db::migrate(&pool).await.expect("migrate");
    db::ensure_instance_meta(&pool).await.expect("meta");
    let queue = Arc::new(JobQueue::new(
        pool.clone(),
        "ops-test",
        Duration::from_secs(60),
    ));
    let router = Arc::new(
        StorageRouter::new(&config.storage, pool.clone(), Some(queue.clone()))
            .await
            .expect("router"),
    );
    let data_dir = config.storage.data_dir.clone();
    let logs = Arc::new(localwayback_admin::logs::LogBuffer::new(100));
    let state = AdminState::new(pool.clone(), Some(queue), Some(router))
        .with_config(Arc::new(config))
        .with_logs(logs);
    Env {
        _dir: dir,
        pool,
        state,
        data_dir,
    }
}

fn app(state: Arc<AdminState>) -> Router {
    localwayback_admin::router(state)
}

async fn request(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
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
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

async fn seed_item(env: &Env, data: &[u8], title: &str) -> String {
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
        &format!("blobs/test/{hash}"),
        data.len() as u64,
        now,
    )
    .await
    .expect("replica");
    let item = NewItem {
        primary_blob_hash: Some(hash.clone()),
        size_bytes: Some(data.len() as i64),
        media_kind: Some("text".to_string()),
        mime: Some("text/plain".to_string()),
        ..NewItem::new(title, "upload", "upload")
    };
    items::insert(&env.pool, &item).await.expect("item")
}

#[tokio::test]
async fn config_endpoint_redacts_every_secret() {
    let env = env().await;
    let app = app(env.state.clone());
    let (status, json) = request(&app, "GET", "/api/v1/admin/config", None).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["read_only"], true);
    assert_eq!(json["live_reload"], false);
    assert_eq!(json["secrets_redacted"], true);
    assert_eq!(json["valid"], true);
    assert!(
        json["restart_required"]
            .as_array()
            .is_some_and(|keys| !keys.is_empty()),
        "restart keys are listed"
    );
    let text = json.to_string();
    assert!(
        !text.contains("planted-access-key"),
        "access key leaked: {text}"
    );
    assert!(
        !text.contains("planted-secret-key"),
        "secret key leaked: {text}"
    );
    assert!(text.contains("<redacted>"));
}

#[tokio::test]
async fn logs_endpoint_filters_and_redacts() {
    let env = env().await;
    let app = app(env.state.clone());
    env.state.logs.push("info", "ingest::dht", "dht tick 1");
    env.state.logs.push(
        "warn",
        "storage::s3",
        "bucket returned 403 token=planted-log-token",
    );
    env.state
        .logs
        .push("error", "storage::s3", "retry exhausted");

    let (status, json) = request(&app, "GET", "/api/v1/admin/logs", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["retained"], 3);
    let dump = json.to_string();
    assert!(
        !dump.contains("planted-log-token"),
        "log buffer leaked secret: {dump}"
    );

    let (status, json) = request(
        &app,
        "GET",
        "/api/v1/admin/logs?level=warn&module=storage",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let lines = json["lines"].as_array().expect("lines");
    assert_eq!(lines.len(), 2);
    assert!(lines.iter().all(|line| line["module"] == "storage::s3"));
    assert_eq!(lines[0]["level"], "warn");
    assert_eq!(lines[1]["level"], "error");
}

#[tokio::test]
async fn backup_create_verify_tamper_and_delete() {
    let env = env().await;
    let app = app(env.state.clone());

    let (status, created) = request(&app, "POST", "/api/v1/admin/backups", None).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let id = created["id"].as_str().expect("backup id").to_string();
    let path = std::path::PathBuf::from(created["path"].as_str().expect("path"));
    assert!(path.exists(), "backup file exists");
    let bytes = std::fs::read(&path).expect("read backup");
    assert_eq!(created["size_bytes"], bytes.len() as i64);
    assert_eq!(
        created["sha256_hex"],
        hex::encode(sha2::Sha256::digest(&bytes)),
        "recorded sha256 matches the file"
    );
    assert!(path.starts_with(env.data_dir.join("backups")));

    let (status, listed) = request(&app, "GET", "/api/v1/admin/backups", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["backups"][0]["id"], id);

    let (status, verified) = request(
        &app,
        "POST",
        &format!("/api/v1/admin/backups/{id}/verify"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(verified["ok"], true);
    assert_eq!(verified["state"], "verified");

    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .and_then(|mut file| std::io::Write::write_all(&mut file, b"tamper"))
        .expect("tamper");
    let (status, tampered) = request(
        &app,
        "POST",
        &format!("/api/v1/admin/backups/{id}/verify"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(tampered["ok"], false);
    assert_eq!(tampered["state"], "mismatch");
    assert!(tampered["error"].as_str().is_some());

    let (status, deleted) =
        request(&app, "DELETE", &format!("/api/v1/admin/backups/{id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deleted["deleted"], true);
    assert_eq!(deleted["file_removed"], true);
    assert!(!path.exists(), "delete removes the file");
    let (_, listed) = request(&app, "GET", "/api/v1/admin/backups", None).await;
    assert_eq!(listed["backups"].as_array().map(Vec::len), Some(0));
}

#[tokio::test]
async fn takedown_apply_tombstones_and_reject_keeps_serving() {
    let env = env().await;
    let app = app(env.state.clone());
    let item_id = seed_item(&env, b"takedown target", "target.txt").await;
    let keep_id = seed_item(&env, b"keep serving", "keep.txt").await;

    let (status, created) = request(
        &app,
        "POST",
        "/api/v1/admin/takedowns",
        Some(serde_json::json!({
            "target_type": "item",
            "target_id": item_id,
            "requester": "rights holder",
            "reason": "claimed copyright"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let takedown_id = created["id"].as_str().expect("takedown id").to_string();
    assert_eq!(created["status"], "received");

    let (status, preview) = request(
        &app,
        "GET",
        &format!("/api/v1/admin/takedowns/{takedown_id}/preview"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(preview["payload_served"], true);
    assert_eq!(preview["metadata_retained"], true);
    assert!(
        preview["will_remove"]
            .as_array()
            .is_some_and(|items| !items.is_empty())
    );

    let (status, applied) = request(
        &app,
        "POST",
        &format!("/api/v1/admin/takedowns/{takedown_id}/apply"),
        Some(serde_json::json!({"notice": "Removed after review."})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert_eq!(applied["status"], "applied");
    assert_eq!(applied["changed"], true);

    let hidden = items::get_visible(&env.pool, &item_id, Access::PRIVILEGED)
        .await
        .expect("get visible");
    assert!(hidden.is_none(), "tombstoned item is not publicly visible");
    let record = items::get(&env.pool, &item_id)
        .await
        .expect("get")
        .expect("item still exists");
    assert!(record.deleted_at.is_some(), "deleted_at is set");
    assert_eq!(
        record.takedown_notice.as_deref(),
        Some("Removed after review."),
        "public notice is stored"
    );

    let (_, rejected) = request(
        &app,
        "POST",
        "/api/v1/admin/takedowns",
        Some(serde_json::json!({
            "target_id": keep_id,
            "requester": "someone",
            "reason": "disputed"
        })),
    )
    .await;
    let keep_takedown = rejected["id"].as_str().expect("takedown id").to_string();
    let (status, rejected) = request(
        &app,
        "POST",
        &format!("/api/v1/admin/takedowns/{keep_takedown}/reject"),
        Some(serde_json::json!({"reason": "fair use; metadata only"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rejected}");
    assert_eq!(rejected["status"], "rejected");
    let still_visible = items::get_visible(&env.pool, &keep_id, Access::PRIVILEGED)
        .await
        .expect("get visible")
        .expect("item stays visible");
    assert!(still_visible.deleted_at.is_none());

    let (status, audit) = request(&app, "GET", "/api/v1/admin/audit?action=takedown.*", None).await;
    assert_eq!(status, StatusCode::OK);
    let dump = audit.to_string();
    assert!(dump.contains("takedown.create"), "{dump}");
    assert!(dump.contains("takedown.apply"), "{dump}");
    assert!(dump.contains("takedown.reject"), "{dump}");
}

#[tokio::test]
async fn applying_a_takedown_blocks_the_blob_until_an_admin_unblocks_it() {
    let env = env().await;
    let app = app(env.state.clone());
    let data = b"blocked after takedown";
    let item_id = seed_item(&env, data, "blocked.txt").await;
    let hash = blake3::hash(data).to_hex().to_string();

    let (_, created) = request(
        &app,
        "POST",
        "/api/v1/admin/takedowns",
        Some(serde_json::json!({
            "target_type": "item",
            "target_id": item_id,
            "requester": "rights holder",
            "reason": "claimed copyright"
        })),
    )
    .await;
    let takedown_id = created["id"].as_str().expect("takedown id").to_string();
    assert!(
        !localwayback_core::repos::blocked_blobs::is_blocked(&env.pool, &hash)
            .await
            .expect("check"),
        "a request alone blocks nothing"
    );

    let (status, applied) = request(
        &app,
        "POST",
        &format!("/api/v1/admin/takedowns/{takedown_id}/apply"),
        Some(serde_json::json!({"notice": "Removed."})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert!(
        localwayback_core::repos::blocked_blobs::is_blocked(&env.pool, &hash)
            .await
            .expect("check"),
        "applying blocks the BLAKE3"
    );

    let (status, listed) = request(&app, "GET", "/api/v1/admin/blocked-blobs", None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["blocked"][0]["blake3_hex"], hash.as_str());
    assert_eq!(listed["blocked"][0]["takedown_id"], takedown_id.as_str());

    let (status, _) = request(
        &app,
        "DELETE",
        "/api/v1/admin/blocked-blobs/not-a-hash",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, body) = request(
        &app,
        "DELETE",
        &format!("/api/v1/admin/blocked-blobs/{hash}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        !localwayback_core::repos::blocked_blobs::is_blocked(&env.pool, &hash)
            .await
            .expect("check")
    );
    let (status, _) = request(
        &app,
        "DELETE",
        &format!("/api/v1/admin/blocked-blobs/{hash}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (_, audit) = request(&app, "GET", "/api/v1/admin/audit?action=takedown.*", None).await;
    assert!(audit.to_string().contains("takedown.unblock"), "{audit}");
}

#[tokio::test]
async fn takedown_tombstones_every_item_sharing_the_blob_in_one_transaction() {
    let env = env().await;
    let app = app(env.state.clone());
    let first = seed_item(&env, b"shared payload", "first.txt").await;
    let second = seed_item(&env, b"shared payload", "second.txt").await;
    let other = seed_item(&env, b"unrelated payload", "other.txt").await;

    let (_, created) = request(
        &app,
        "POST",
        "/api/v1/admin/takedowns",
        Some(serde_json::json!({
            "target_id": first,
            "requester": "rights holder",
            "reason": "claimed copyright"
        })),
    )
    .await;
    let takedown_id = created["id"].as_str().expect("takedown id").to_string();

    let (status, preview) = request(
        &app,
        "GET",
        &format!("/api/v1/admin/takedowns/{takedown_id}/preview"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let affected: Vec<String> = preview["affected_item_ids"]
        .as_array()
        .expect("affected")
        .iter()
        .map(|value| value.as_str().expect("id").to_string())
        .collect();
    assert_eq!(affected, vec![first.clone(), second.clone()]);
    assert_eq!(preview["payload_served"], true);

    let (status, applied) = request(
        &app,
        "POST",
        &format!("/api/v1/admin/takedowns/{takedown_id}/apply"),
        Some(serde_json::json!({"notice": "Removed for rights holder."})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{applied}");

    for id in [&first, &second] {
        assert!(
            items::get_visible(&env.pool, id, Access::PRIVILEGED)
                .await
                .expect("visible")
                .is_none(),
            "{id} no longer serves"
        );
        let record = items::get(&env.pool, id)
            .await
            .expect("get")
            .expect("row kept");
        assert!(record.deleted_at.is_some());
        assert_eq!(
            record.takedown_notice.as_deref(),
            Some("Removed for rights holder.")
        );
        assert!(record.primary_blob_hash.is_some(), "metadata retained");
    }
    let untouched = items::get(&env.pool, &other)
        .await
        .expect("get")
        .expect("row");
    assert!(untouched.deleted_at.is_none());
    assert!(untouched.takedown_notice.is_none());

    // The blob itself is not deleted.
    let hash = blake3::hash(b"shared payload").to_hex().to_string();
    assert!(blobs::get(&env.pool, &hash).await.expect("blob").is_some());

    // The audit row is part of the same transaction and names every item.
    let rows = audit::for_target(&env.pool, "takedown", &takedown_id)
        .await
        .expect("audit");
    let apply = rows
        .iter()
        .find(|row| row.action == "takedown.apply")
        .expect("apply audit row");
    let detail = apply.detail_json.clone().unwrap_or_default();
    assert!(
        detail.contains(&first) && detail.contains(&second),
        "{detail}"
    );
}

#[tokio::test]
async fn takedown_audit_rows_name_the_signed_in_actor() {
    let env = env().await;
    let item_id = seed_item(&env, b"actor payload", "actor.txt").await;
    let jane = env.state.with_actor(&Actor("jane".to_string()));

    let record = takedowns::create(
        &jane,
        &takedowns::NewTakedown {
            target_type: "item".to_string(),
            target_id: item_id.clone(),
            requester: "claimant".to_string(),
            reason: "reason".to_string(),
            notice: None,
        },
    )
    .await
    .expect("create");
    takedowns::apply(&jane, &record.id, None)
        .await
        .expect("apply");

    let applied = takedowns::get(&env.pool, &record.id).await.expect("get");
    assert_eq!(applied.decided_by.as_deref(), Some("jane"));
    let rows = audit::for_target(&env.pool, "takedown", &record.id)
        .await
        .expect("audit");
    assert!(rows.len() >= 2);
    assert!(rows.iter().all(|row| row.actor == "jane"), "{rows:?}");

    // A rejection by someone else is attributed to them, and the default
    // single-operator state is explicit.
    let other = seed_item(&env, b"second actor payload", "second.txt").await;
    let created = takedowns::create(
        &env.state,
        &takedowns::NewTakedown {
            target_type: "item".to_string(),
            target_id: other,
            requester: "claimant".to_string(),
            reason: "reason".to_string(),
            notice: None,
        },
    )
    .await
    .expect("create");
    let bob = env.state.with_actor(&Actor("bob".to_string()));
    takedowns::reject(&bob, &created.id, "no basis")
        .await
        .expect("reject");
    let rejected = takedowns::get(&env.pool, &created.id).await.expect("get");
    assert_eq!(rejected.decided_by.as_deref(), Some("bob"));
    let rows = audit::for_target(&env.pool, "takedown", &created.id)
        .await
        .expect("audit");
    let create_row = rows.iter().find(|row| row.action == "takedown.create");
    assert_eq!(
        create_row.map(|row| row.actor.as_str()),
        Some(localwayback_admin::SINGLE_OPERATOR)
    );
}
