//! Parity engine tests: shard geometry, loss detection and repair.
//!
//! Every test builds its own temporary SQLite database and local tier, so no
//! network, object store, job runner or external binary is involved.

use std::sync::Arc;
use std::time::Duration;

use localwayback_core::config::{Config, DatabaseConfig, ParityConfig};
use localwayback_core::db;
use localwayback_core::domain::ParityState;
use localwayback_core::jobs::runner::execute_job;
use localwayback_core::jobs::{JobQueue, JobRegistry};
use localwayback_core::repos::{blobs, parity as repo, replicas};
use localwayback_parity::{
    CreateOutcome, CreateRequest, PARITY_CREATE, ParityError, ParityService, register_parity_jobs,
};
use localwayback_storage::StorageRouter;
use localwayback_storage::key::blob_key;
use sqlx::AnyPool;
use tempfile::TempDir;
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

const DATA_SHARDS: usize = 3;
const PARITY_SHARDS: usize = 2;

/// A booted single-tier instance plus its job queue.
struct Env {
    /// Keeps the temporary directory alive for the whole test.
    #[allow(dead_code)]
    _dir: TempDir,
    config: Config,
    pool: AnyPool,
    queue: Arc<JobQueue>,
    router: Arc<StorageRouter>,
}

async fn make_env(configure: impl FnOnce(&mut Config)) -> Env {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config {
        database: DatabaseConfig {
            url: format!("sqlite://{}", dir.path().join("parity.db").display()),
            max_connections: 2,
        },
        ..Config::default()
    };
    config.storage.data_dir = dir.path().join("data");
    config.storage.tiers[0].root = Some(dir.path().join("hot"));
    configure(&mut config);
    config.validate().expect("test config must be valid");
    std::fs::create_dir_all(&config.storage.data_dir).expect("data dir");

    let pool = db::connect(&config.database).await.expect("db connect");
    db::migrate(&pool).await.expect("migrate");
    db::ensure_instance_meta(&pool).await.expect("meta");
    let queue = Arc::new(JobQueue::new(
        pool.clone(),
        "parity-test",
        Duration::from_secs(60),
    ));
    let router = Arc::new(
        StorageRouter::new(&config.storage, pool.clone(), Some(queue.clone()))
            .await
            .expect("router"),
    );
    Env {
        _dir: dir,
        config,
        pool,
        queue,
        router,
    }
}

async fn enabled_env() -> Env {
    make_env(|config| {
        config.parity.enabled = true;
        config.parity.data_shards = DATA_SHARDS;
        config.parity.parity_shards = PARITY_SHARDS;
    })
    .await
}

fn service(env: &Env) -> Arc<ParityService> {
    Arc::new(ParityService::new(
        env.config.parity.clone(),
        env.router.clone(),
    ))
}

fn payload(size: usize) -> Vec<u8> {
    (0..size)
        .map(|index| (index as u8).wrapping_mul(37).wrapping_add(11))
        .collect()
}

/// Store a blob through the router and return its BLAKE3 hash.
async fn put_blob(env: &Env, data: &[u8]) -> String {
    let hash = blake3::hash(data).to_hex().to_string();
    env.router
        .put(
            Box::pin(std::io::Cursor::new(data.to_vec())),
            "default",
            Some(data.len() as u64),
            Some(&hash),
        )
        .await
        .expect("put blob")
        .blob_hash
}

async fn create_set(env: &Env, data: &[u8]) -> CreateOutcome {
    let hash = put_blob(env, data).await;
    service(env)
        .create(
            &CreateRequest {
                blob_hash: hash,
                collection: None,
            },
            "test",
        )
        .await
        .expect("create parity")
}

async fn read_blob(env: &Env, hash: &str) -> Vec<u8> {
    let mut reader = env.router.get(hash, None).await.expect("open blob");
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await.expect("read blob");
    bytes
}

async fn shard_row(env: &Env, set_id: &str, index: usize) -> repo::ParityShardRecord {
    repo::shards(&env.pool, set_id)
        .await
        .expect("shard rows")
        .into_iter()
        .find(|row| row.shard_index == index as i64)
        .unwrap_or_else(|| panic!("set {set_id} has no shard {index}"))
}

/// Remove every replica of one shard, as a lost tier would.
async fn lose_shard(env: &Env, set_id: &str, index: usize) {
    let row = shard_row(env, set_id, index).await;
    let copies = replicas::list_for_blob(&env.pool, &row.blob_hash)
        .await
        .expect("replicas");
    assert!(!copies.is_empty(), "shard {index} had no replica to lose");
    for copy in copies {
        env.router
            .delete_replica(&row.blob_hash, &copy.tier)
            .await
            .expect("drop replica");
    }
}

/// Flip bytes in place so the shard keeps its length but not its digest.
async fn corrupt_shard(env: &Env, set_id: &str, index: usize) {
    let row = shard_row(env, set_id, index).await;
    let key = blob_key(&row.blob_hash).expect("blob key");
    let root = env
        .config
        .storage
        .tiers
        .first()
        .and_then(|tier| tier.root.clone())
        .expect("local tier root");
    let path = root.join(key);
    let mut bytes = std::fs::read(&path).expect("read shard file");
    assert!(bytes.len() > 4);
    for byte in bytes.iter_mut().take(4) {
        *byte ^= 0xff;
    }
    std::fs::write(&path, &bytes).expect("write corrupt shard");
}

#[tokio::test]
async fn create_reports_geometry_and_is_idempotent() {
    let env = enabled_env().await;
    let data = payload(1_000);
    let outcome = create_set(&env, &data).await;

    assert!(outcome.created);
    assert_eq!(outcome.set.state, "ready");
    let chunk = 1_000u64.div_ceil(DATA_SHARDS as u64);
    assert_eq!(outcome.set.shard_bytes, chunk as i64);
    assert_eq!(
        outcome.stored_bytes,
        chunk * (DATA_SHARDS + PARITY_SHARDS) as u64
    );

    let rows = repo::shards(&env.pool, &outcome.set.id)
        .await
        .expect("rows");
    assert_eq!(rows.len(), DATA_SHARDS + PARITY_SHARDS);
    assert_eq!(
        rows.iter().filter(|row| *row.is_parity).count(),
        PARITY_SHARDS
    );

    let again = service(&env)
        .create(
            &CreateRequest {
                blob_hash: outcome.set.blob_hash.clone(),
                collection: None,
            },
            "test",
        )
        .await
        .expect("idempotent create");
    assert!(!again.created);
    assert_eq!(again.set.id, outcome.set.id);
}

#[tokio::test]
async fn verify_ready_set_reports_no_losses() {
    let env = enabled_env().await;
    let outcome = create_set(&env, &payload(600)).await;
    let report = service(&env)
        .verify(&outcome.set.id, false, "test")
        .await
        .expect("verify");
    assert_eq!(report.state, ParityState::Ready, "report: {report:?}");
    assert_eq!(report.lost, 0);
    assert_eq!(report.present, DATA_SHARDS + PARITY_SHARDS);
    assert!(report.repairable);
    assert_eq!(
        repo::get(&env.pool, &outcome.set.id)
            .await
            .expect("get")
            .expect("set")
            .state,
        "ready"
    );
}

#[tokio::test]
async fn missing_parity_shard_is_repaired() {
    let env = enabled_env().await;
    let outcome = create_set(&env, &payload(900)).await;
    lose_shard(&env, &outcome.set.id, DATA_SHARDS).await;

    let report = service(&env)
        .verify(&outcome.set.id, false, "test")
        .await
        .expect("verify");
    assert_eq!(report.lost, 1);
    assert_eq!(report.state, ParityState::Degraded);
    assert!(report.repairable);

    let repair = service(&env)
        .repair(&outcome.set.id, false, "test")
        .await
        .expect("repair");
    assert_eq!(repair.rebuilt_shards, vec![DATA_SHARDS]);
    assert!(!repair.source_restored);

    let report = service(&env)
        .verify(&outcome.set.id, false, "test")
        .await
        .expect("verify after repair");
    assert_eq!(report.state, ParityState::Ready);
    assert_eq!(report.lost, 0);
}

#[tokio::test]
async fn missing_data_shard_is_reconstructed_from_survivors() {
    let env = enabled_env().await;
    let data = payload(1_000);
    let outcome = create_set(&env, &data).await;
    let chunk = 1_000usize.div_ceil(DATA_SHARDS);
    let expected_shard = data[chunk..chunk * 2].to_vec();

    lose_shard(&env, &outcome.set.id, 1).await;
    let report = service(&env)
        .verify(&outcome.set.id, false, "test")
        .await
        .expect("verify");
    assert_eq!(report.lost, 1);

    let repair = service(&env)
        .repair(&outcome.set.id, false, "test")
        .await
        .expect("repair");
    assert_eq!(repair.rebuilt_shards, vec![1]);
    assert_eq!(repair.state, ParityState::Ready);

    // The reconstructed shard is byte-identical to the original chunk.
    let row = shard_row(&env, &outcome.set.id, 1).await;
    assert_eq!(read_blob(&env, &row.blob_hash).await, expected_shard);
    // And the source blob is untouched.
    assert_eq!(read_blob(&env, &outcome.set.blob_hash).await, data);
    assert!(!repair.source_restored);
}

#[tokio::test]
async fn corrupt_shard_is_detected_by_checksum_and_repaired() {
    let env = enabled_env().await;
    let outcome = create_set(&env, &payload(750)).await;
    corrupt_shard(&env, &outcome.set.id, 2).await;

    let report = service(&env)
        .verify(&outcome.set.id, false, "test")
        .await
        .expect("verify");
    assert_eq!(report.lost, 1, "report: {report:?}");
    let corrupt = report
        .shards
        .iter()
        .find(|shard| !shard.present)
        .expect("one shard is unusable");
    assert!(
        corrupt
            .problem
            .as_deref()
            .unwrap_or_default()
            .contains("checksum"),
        "unexpected problem: {corrupt:?}"
    );
    assert_eq!(report.state, ParityState::Degraded);

    service(&env)
        .repair(&outcome.set.id, false, "test")
        .await
        .expect("repair");
    let report = service(&env)
        .verify(&outcome.set.id, false, "test")
        .await
        .expect("verify after repair");
    assert_eq!(report.state, ParityState::Ready);
}

#[tokio::test]
async fn too_many_losses_is_refused_and_the_source_is_kept() {
    let env = enabled_env().await;
    let data = payload(500);
    let outcome = create_set(&env, &data).await;
    for index in [0usize, 1, DATA_SHARDS] {
        lose_shard(&env, &outcome.set.id, index).await;
    }

    let report = service(&env)
        .verify(&outcome.set.id, false, "test")
        .await
        .expect("verify");
    assert_eq!(report.lost, PARITY_SHARDS + 1);
    assert_eq!(report.state, ParityState::Failed);
    assert!(!report.repairable);

    let err = service(&env)
        .repair(&outcome.set.id, false, "test")
        .await
        .expect_err("repair must refuse");
    match err {
        ParityError::TooManyLosses { lost, parity } => {
            assert_eq!(lost, PARITY_SHARDS + 1);
            assert_eq!(parity, PARITY_SHARDS);
        }
        other => panic!("unexpected error: {other}"),
    }

    // The one rule that matters: parity never deletes the source.
    assert_eq!(read_blob(&env, &outcome.set.blob_hash).await, data);
}

#[tokio::test]
async fn lost_source_blob_is_restored_from_shards() {
    let env = enabled_env().await;
    let data = payload(420);
    let outcome = create_set(&env, &data).await;

    for copy in replicas::list_for_blob(&env.pool, &outcome.set.blob_hash)
        .await
        .expect("source replicas")
    {
        env.router
            .delete_replica(&outcome.set.blob_hash, &copy.tier)
            .await
            .expect("drop source replica");
    }
    assert!(
        env.router.get(&outcome.set.blob_hash, None).await.is_err(),
        "source should be unreadable"
    );

    let repair = service(&env)
        .repair(&outcome.set.id, false, "test")
        .await
        .expect("repair source");
    assert!(repair.source_restored);
    assert!(repair.rebuilt_shards.is_empty());
    assert_eq!(read_blob(&env, &outcome.set.blob_hash).await, data);
}

#[tokio::test]
async fn delete_removes_parity_only() {
    let env = enabled_env().await;
    let data = payload(800);
    let outcome = create_set(&env, &data).await;
    let shard_hashes = repo::shard_hashes(&env.pool, &outcome.set.id)
        .await
        .expect("shard hashes");

    let report = service(&env)
        .delete(&outcome.set.id, "test")
        .await
        .expect("delete");
    assert!(!report.released_blobs.is_empty());
    assert!(
        repo::get(&env.pool, &outcome.set.id)
            .await
            .expect("get")
            .is_none()
    );
    assert!(
        repo::shards(&env.pool, &outcome.set.id)
            .await
            .expect("rows")
            .is_empty()
    );

    // The source blob and its bytes survive.
    assert_eq!(read_blob(&env, &outcome.set.blob_hash).await, data);
    // At least one shard blob is gone from the blob table.
    let mut gone = false;
    for hash in &shard_hashes {
        if hash == &outcome.set.blob_hash {
            continue;
        }
        if blobs::get(&env.pool, hash)
            .await
            .expect("blob lookup")
            .is_none()
        {
            gone = true;
            break;
        }
    }
    assert!(gone, "no shard blob was released");
}

#[tokio::test]
async fn delete_keeps_a_shard_blob_that_a_web_capture_still_uses() {
    let env = enabled_env().await;
    let data = payload(800);
    let outcome = create_set(&env, &data).await;
    let shared = repo::shard_hashes(&env.pool, &outcome.set.id)
        .await
        .expect("shard hashes")
        .into_iter()
        .find(|hash| hash != &outcome.set.blob_hash)
        .expect("a shard blob");
    localwayback_core::db::query(
        "INSERT INTO web_captures
             (id, original_url, url_key, timestamp_14, source_type, origin,
              payload_present, payload_blob_hash, created_at, updated_at)
         VALUES ('cap-1', 'http://example.test/', 'test,example)/', '20200101000000',
                 'upload', 'upload', 1, ?, 1, 1)",
    )
    .bind(&shared)
    .execute(&env.pool)
    .await
    .expect("capture row");

    service(&env)
        .delete(&outcome.set.id, "test")
        .await
        .expect("delete");

    assert!(
        blobs::get(&env.pool, &shared)
            .await
            .expect("lookup")
            .is_some(),
        "a blob another table references is not released"
    );
    assert!(
        env.router.get(&shared, None).await.is_ok(),
        "its bytes are still readable"
    );
    let capture_blob: Option<String> = localwayback_core::db::query_scalar(
        "SELECT payload_blob_hash FROM web_captures WHERE id = 'cap-1'",
    )
    .fetch_one(&env.pool)
    .await
    .expect("capture");
    assert_eq!(capture_blob.as_deref(), Some(shared.as_str()));
}

#[tokio::test]
async fn a_shard_file_that_vanished_is_a_lost_shard_not_a_server_error() {
    let env = enabled_env().await;
    let data = payload(500);
    let outcome = create_set(&env, &data).await;
    let row = shard_row(&env, &outcome.set.id, 0).await;
    let root = env
        .config
        .storage
        .tiers
        .first()
        .and_then(|tier| tier.root.clone())
        .expect("local tier root");
    // The replica row still says "present", but the file is gone.
    std::fs::remove_file(root.join(blob_key(&row.blob_hash).expect("blob key")))
        .expect("remove shard file");

    let report = service(&env)
        .verify(&outcome.set.id, false, "test")
        .await
        .expect("verify reports the loss instead of failing");
    assert_eq!(report.lost, 1);
    assert!(report.repairable);

    let repair = service(&env)
        .repair(&outcome.set.id, false, "test")
        .await
        .expect("repair");
    assert_eq!(repair.rebuilt_shards, vec![0]);
    assert_eq!(read_blob(&env, &outcome.set.blob_hash).await, data);
}

#[tokio::test]
async fn disabled_parity_refuses_every_mutation() {
    let env = make_env(|_| {}).await;
    assert!(!env.config.parity.enabled);
    let service = service(&env);
    let receipt = put_blob(&env, &payload(200)).await;
    let request = CreateRequest {
        blob_hash: receipt.clone(),
        collection: None,
    };

    assert!(matches!(
        service.create(&request, "test").await,
        Err(ParityError::Disabled)
    ));
    assert!(matches!(
        service.verify(&receipt, false, "test").await,
        Err(ParityError::Disabled)
    ));
    assert!(matches!(
        service.repair(&receipt, false, "test").await,
        Err(ParityError::Disabled)
    ));
    assert!(matches!(
        service.delete(&receipt, "test").await,
        Err(ParityError::Disabled)
    ));
    assert!(
        repo::list(&env.pool, 10).await.expect("list").is_empty(),
        "a disabled engine must not write rows"
    );
}

#[tokio::test]
async fn oversized_blob_is_refused_before_writing() {
    let env = make_env(|config| {
        config.parity.enabled = true;
        config.parity.data_shards = DATA_SHARDS;
        config.parity.parity_shards = PARITY_SHARDS;
        config.parity.max_blob_bytes = 100;
    })
    .await;
    let hash = put_blob(&env, &payload(400)).await;
    let err = service(&env)
        .create(
            &CreateRequest {
                blob_hash: hash,
                collection: None,
            },
            "test",
        )
        .await
        .expect_err("oversized blob");
    assert!(matches!(&err, ParityError::TooLarge { .. }), "{err}");
    assert!(repo::list(&env.pool, 10).await.expect("list").is_empty());

    let env = make_env(|config| {
        config.parity.enabled = true;
        config.parity.data_shards = DATA_SHARDS;
        config.parity.parity_shards = PARITY_SHARDS;
        config.parity.max_blob_bytes = 10_000;
        config.parity.shard_max_bytes = 10;
    })
    .await;
    let hash = put_blob(&env, &payload(400)).await;
    let err = service(&env)
        .create(
            &CreateRequest {
                blob_hash: hash,
                collection: None,
            },
            "test",
        )
        .await
        .expect_err("shard too large");
    assert!(matches!(&err, ParityError::ShardTooLarge { .. }), "{err}");
}

#[tokio::test]
async fn create_job_runs_and_disabled_job_fails_loudly() {
    let env = enabled_env().await;
    let service = service(&env);
    let mut registry = JobRegistry::new();
    register_parity_jobs(&mut registry, service.clone());
    let receipt = put_blob(&env, &payload(300)).await;

    env.queue
        .enqueue(
            PARITY_CREATE,
            &serde_json::json!({"blob_hash": receipt, "dry_run": true}),
            10,
        )
        .await
        .expect("enqueue dry run");
    let job = env
        .queue
        .claim(PARITY_CREATE, 1)
        .await
        .expect("claim")
        .expect("job");
    execute_job(
        env.queue.clone(),
        registry.get(PARITY_CREATE).expect("handler"),
        job.clone(),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(
        env.queue
            .get(&job.id)
            .await
            .expect("get")
            .expect("row")
            .status,
        "succeeded"
    );
    assert!(
        repo::for_blob(&env.pool, &receipt)
            .await
            .expect("lookup")
            .is_none(),
        "a dry run must not create a set"
    );

    // A disabled config fails the job instead of retrying forever.
    let disabled = Arc::new(ParityService::new(
        ParityConfig::default(),
        env.router.clone(),
    ));
    let mut disabled_registry = JobRegistry::new();
    register_parity_jobs(&mut disabled_registry, disabled);
    env.queue
        .enqueue(
            PARITY_CREATE,
            &serde_json::json!({"blob_hash": receipt}),
            10,
        )
        .await
        .expect("enqueue");
    let job = env
        .queue
        .claim(PARITY_CREATE, 1)
        .await
        .expect("claim")
        .expect("job");
    execute_job(
        env.queue.clone(),
        disabled_registry.get(PARITY_CREATE).expect("handler"),
        job.clone(),
        CancellationToken::new(),
    )
    .await;
    let row = env.queue.get(&job.id).await.expect("get").expect("row");
    assert_eq!(row.status, "failed");
    assert!(
        row.last_error
            .as_deref()
            .unwrap_or_default()
            .contains("parity.enabled"),
        "unexpected error: {:?}",
        row.last_error
    );
}

#[tokio::test]
async fn repetitive_shards_are_refused_instead_of_collapsing() {
    let env = enabled_env().await;
    let data = vec![0u8; 1_000];
    let hash = put_blob(&env, &data).await;
    let error = service(&env)
        .create(
            &CreateRequest {
                blob_hash: hash,
                collection: None,
            },
            "test",
        )
        .await
        .expect_err("identical shards must be refused");
    assert!(
        error.to_string().contains("not distinct"),
        "unexpected error: {error}"
    );
    assert!(
        repo::for_blob(&env.pool, &blake3::hash(&data).to_hex())
            .await
            .expect("lookup")
            .is_none()
    );
}
