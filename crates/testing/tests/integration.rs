//! End-to-end Phase 1 tests: concurrent 64 MiB placement, read failover, job
//! crash recovery, replication ordering and watermark eviction.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use localwayback_core::config::PlacementRule;
use localwayback_core::domain::PlacementMode;
use localwayback_core::ids::now_ms;
use localwayback_core::jobs::runner::execute_job;
use localwayback_core::jobs::{JobContext, JobHandler, JobOutcome};
use localwayback_core::repos::{audit, blobs, items, replicas};
use localwayback_storage::backend::StorageBackend;
use localwayback_storage::local::LocalFsBackend;
use localwayback_testing::{
    FaultyBackend, PatternReader, drain_counted, pattern_digests, router_with_backends, test_env,
    test_env_with,
};
use serde_json::{Value, json};
use sha2::Digest;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn sixty_four_mib_stream_to_two_tiers_concurrently() {
    let env = test_env_with(&["hot", "warm"], PlacementMode::SimultaneousFanout, |_| {}).await;

    let size = 64 * 1024 * 1024u64;
    let expected = pattern_digests(size, 42);
    let reader = PatternReader::new(size, 42);
    let max_request = reader.max_request.clone();
    let reads = reader.reads.clone();

    let receipt = env
        .router
        .put(
            Box::pin(reader),
            "default",
            Some(size),
            Some(&expected.blake3_hex),
        )
        .await
        .expect("put 64 MiB");

    assert_eq!(receipt.size_bytes, size);
    assert_eq!(receipt.blob_hash, expected.blake3_hex);
    assert_eq!(receipt.sha256_hex, expected.sha256_hex);
    assert_eq!(receipt.replicas.len(), 2, "both tiers written");
    assert_eq!(receipt.enqueued.len(), 0, "fanout needs no replication");

    // Bounded input: the router reads in 64 KiB chunks, never 64 MiB at once.
    assert!(
        max_request.load(Ordering::Relaxed) <= 128 * 1024,
        "source read requested {} bytes",
        max_request.load(Ordering::Relaxed)
    );
    assert!(
        reads.load(Ordering::Relaxed) >= 1_000,
        "source was read {} times",
        reads.load(Ordering::Relaxed)
    );

    let blob = blobs::get(&env.pool, &receipt.blob_hash)
        .await
        .expect("blob row")
        .expect("blob exists");
    assert_eq!(u64::try_from(blob.size_bytes).unwrap_or(0), size);
    for tier in ["hot", "warm"] {
        let replica = replicas::get(&env.pool, &receipt.blob_hash, tier)
            .await
            .expect("replica query")
            .expect("replica exists");
        assert_eq!(replica.state, "present");
        assert_eq!(replica.checksum_ok.map(|v| v.0), Some(true));
        assert_eq!(replica.bytes_on_disk, Some(size as i64));
    }

    let (digests, max_chunk, read_count) =
        drain_counted(env.router.get(&receipt.blob_hash, None).await.expect("get")).await;
    assert_eq!(digests.blake3_hex, receipt.blob_hash);
    assert_eq!(digests.bytes, size);
    assert!(
        max_chunk <= 128 * 1024,
        "router delivered a {max_chunk}-byte chunk"
    );
    assert!(read_count >= 1_000, "router read {read_count} chunks");
}

#[tokio::test]
async fn mid_read_failure_fails_over_to_second_replica() {
    let env = test_env_with(&["hot", "warm"], PlacementMode::SimultaneousFanout, |_| {}).await;

    let hot_root = env.dir.path().join("hot");
    let warm_root = env.dir.path().join("warm");
    let faulty_inner: Arc<dyn StorageBackend> =
        Arc::new(LocalFsBackend::new("hot", &hot_root).expect("hot backend"));
    let faulty = FaultyBackend::failing_reads(faulty_inner, 300_000);
    let warm: Arc<dyn StorageBackend> =
        Arc::new(LocalFsBackend::new("warm", &warm_root).expect("warm backend"));

    let faulty_backend: Arc<dyn StorageBackend> = faulty.clone();
    let router = router_with_backends(
        &env.config,
        env.pool.clone(),
        env.queue.clone(),
        vec![
            ("hot".to_string(), faulty_backend),
            ("warm".to_string(), warm),
        ],
    )
    .await;

    let data = vec![0xABu8; 1024 * 1024];
    let hash = blake3::hash(&data).to_hex().to_string();
    let receipt = router
        .put(
            Box::pin(std::io::Cursor::new(data.clone())),
            "default",
            Some(data.len() as u64),
            Some(&hash),
        )
        .await
        .expect("put");
    assert_eq!(receipt.replicas.len(), 2);

    let (digests, _max_chunk, _reads) =
        drain_counted(router.get(&receipt.blob_hash, None).await.expect("get")).await;

    // The full stream arrives despite the first replica failing mid-body.
    assert_eq!(digests.blake3_hex, receipt.blob_hash);
    assert_eq!(digests.bytes, data.len() as u64);
    assert_eq!(digests.sha256_hex, hex::encode(sha2::Sha256::digest(&data)));

    assert!(
        faulty.stats().read_failures.load(Ordering::Relaxed) >= 1,
        "fault was not triggered"
    );
    assert!(
        faulty.stats().read_bytes.load(Ordering::Relaxed) > 0,
        "no bytes were delivered before the failure"
    );

    let hot_replica = replicas::get(&env.pool, &receipt.blob_hash, "hot")
        .await
        .expect("replica query")
        .expect("hot replica");
    assert_eq!(hot_replica.state, "corrupt");
    let warm_replica = replicas::get(&env.pool, &receipt.blob_hash, "warm")
        .await
        .expect("replica query")
        .expect("warm replica");
    assert_eq!(warm_replica.state, "present");

    let jobs = env.queue.list(50).await.expect("jobs");
    let heal = jobs
        .iter()
        .find(|job| job.kind == "blob_heal")
        .expect("a heal job should be enqueued");
    let payload: Value = heal.payload().expect("payload");
    assert_eq!(payload["blob_hash"], receipt.blob_hash);
}

#[tokio::test]
async fn watermark_eviction_only_evicts_unpinned_multi_replica_blobs() {
    let env = test_env_with(
        &["hot", "warm"],
        PlacementMode::SimultaneousFanout,
        |config| {
            config.storage.tiers[0].max_bytes = Some(1_000);
            config.storage.tiers[0].high_watermark_pct = Some(80);
            config.storage.tiers[0].low_watermark_pct = Some(50);
            config.storage.placement.rules.insert(
                "hot_only".to_string(),
                PlacementRule {
                    write: vec!["hot".to_string()],
                    replicate: Vec::new(),
                    mode: PlacementMode::DirectToTier,
                    min_bytes: 0,
                    quorum: None,
                },
            );
        },
    )
    .await;

    let pinned_data = vec![b'A'; 400];
    let unpinned_data = vec![b'B'; 400];
    let single_data = vec![b'C'; 400];

    let pinned = env.put_bytes(&pinned_data, "default").await;
    let unpinned = env.put_bytes(&unpinned_data, "default").await;
    let single = env.put_bytes(&single_data, "hot_only").await;

    let pinned_item = items::NewItem {
        primary_blob_hash: Some(pinned.blob_hash.clone()),
        pinned: true,
        ..items::NewItem::new("pinned item", "upload", "upload")
    };
    items::insert(&env.pool, &pinned_item)
        .await
        .expect("insert pinned item");

    assert_eq!(
        replicas::tier_used_bytes(&env.pool, "hot")
            .await
            .expect("used"),
        1_200
    );

    let report = env
        .router
        .evict_to_watermark("hot")
        .await
        .expect("eviction");
    assert_eq!(
        report.evicted, 1,
        "only the unpinned multi-replica blob is eligible"
    );
    assert_eq!(report.used_before, 1_200);
    assert!(report.used_after <= report.high_watermark_bytes);
    assert!(report.freed_bytes >= 400);

    let pinned_hot = replicas::get(&env.pool, &pinned.blob_hash, "hot")
        .await
        .expect("query")
        .expect("row");
    assert_eq!(
        pinned_hot.state, "present",
        "pinned blob must not be evicted"
    );

    let unpinned_hot = replicas::get(&env.pool, &unpinned.blob_hash, "hot")
        .await
        .expect("query")
        .expect("row");
    assert_eq!(unpinned_hot.state, "missing");
    let unpinned_warm = replicas::get(&env.pool, &unpinned.blob_hash, "warm")
        .await
        .expect("query")
        .expect("row");
    assert_eq!(
        unpinned_warm.state, "present",
        "the other replica must survive"
    );

    let single_hot = replicas::get(&env.pool, &single.blob_hash, "hot")
        .await
        .expect("query")
        .expect("row");
    assert_eq!(
        single_hot.state, "present",
        "single-replica blob must not be evicted"
    );

    let entries = audit::recent(&env.pool, 20).await.expect("audit");
    assert!(
        entries.iter().any(|entry| entry.action == "replica.evict"
            && entry.target_id.as_deref() == Some(unpinned.blob_hash.as_str())),
        "eviction must be audited"
    );
}

struct CountingHandler {
    kind: &'static str,
    runs: Arc<AtomicUsize>,
}

#[async_trait]
impl JobHandler for CountingHandler {
    fn kind(&self) -> &'static str {
        self.kind
    }

    async fn run(&self, _ctx: &JobContext, _payload: Value) -> JobOutcome {
        self.runs.fetch_add(1, Ordering::SeqCst);
        JobOutcome::Success
    }
}

#[tokio::test]
async fn job_retry_survives_simulated_crash() {
    let env = test_env().await;
    let queue = env.new_queue("crashy-worker", Duration::from_millis(100));
    let runs = Arc::new(AtomicUsize::new(0));

    let job_id = queue
        .enqueue_with("counter", &json!({}), 0, now_ms(), 3, None)
        .await
        .expect("enqueue");

    // First attempt is claimed, then the worker "dies" without heartbeating.
    let first = queue
        .claim("counter", 1)
        .await
        .expect("claim")
        .expect("first attempt");
    assert_eq!(first.attempts, 1);
    drop(first);

    tokio::time::sleep(Duration::from_millis(180)).await;
    let reclaimed = queue.reclaim_expired().await.expect("reclaim");
    assert_eq!(reclaimed, 1, "expired lease must be reclaimed");

    let second = queue
        .claim("counter", 1)
        .await
        .expect("claim")
        .expect("second attempt");
    assert_eq!(second.attempts, 2, "attempt counter survives the crash");

    let handler: Arc<dyn JobHandler> = Arc::new(CountingHandler {
        kind: "counter",
        runs: runs.clone(),
    });
    execute_job(queue.clone(), handler, second, CancellationToken::new()).await;

    let row = queue.get(&job_id).await.expect("get").expect("row");
    assert_eq!(row.status, "succeeded");
    assert_eq!(row.attempts, 2);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn hot_then_replicate_and_migration_ordering() {
    let env = test_env().await;
    let data = b"replicate me to the warm tier".to_vec();
    let receipt = env.put_bytes(&data, "default").await;

    assert_eq!(receipt.replicas, vec!["hot".to_string()]);
    assert_eq!(receipt.enqueued, vec!["warm".to_string()]);
    assert!(
        replicas::get(&env.pool, &receipt.blob_hash, "warm")
            .await
            .expect("query")
            .is_none(),
        "warm replica must not exist before the job runs"
    );

    let job = env
        .queue
        .claim("tier_replicate", 1)
        .await
        .expect("claim")
        .expect("replication job");
    let handler = env.registry.get("tier_replicate").expect("handler");
    execute_job(
        env.queue.clone(),
        handler,
        job.clone(),
        CancellationToken::new(),
    )
    .await;

    let job_row = env.queue.get(&job.id).await.expect("get").expect("row");
    assert_eq!(job_row.status, "succeeded");
    let warm = replicas::get(&env.pool, &receipt.blob_hash, "warm")
        .await
        .expect("query")
        .expect("warm replica");
    assert_eq!(warm.state, "present");
    assert!(
        env.router
            .verify_replica(&receipt.blob_hash, "warm")
            .await
            .expect("verify")
    );

    // Migration: target exists and verifies, then the source is deleted.
    env.queue
        .enqueue(
            "tier_replicate",
            &json!({
                "blob_hash": receipt.blob_hash,
                "target_tier": "warm",
                "source_tier": "hot",
                "delete_source": true,
            }),
            10,
        )
        .await
        .expect("enqueue migration");
    let migration = env
        .queue
        .claim("tier_replicate", 1)
        .await
        .expect("claim")
        .expect("migration job");
    let handler = env.registry.get("tier_replicate").expect("handler");
    execute_job(
        env.queue.clone(),
        handler,
        migration.clone(),
        CancellationToken::new(),
    )
    .await;
    let row = env
        .queue
        .get(&migration.id)
        .await
        .expect("get")
        .expect("row");
    assert_eq!(row.status, "succeeded");

    let hot = replicas::get(&env.pool, &receipt.blob_hash, "hot")
        .await
        .expect("query")
        .expect("hot row");
    assert_eq!(hot.state, "missing", "source deleted only after commit");
    let warm = replicas::get(&env.pool, &receipt.blob_hash, "warm")
        .await
        .expect("query")
        .expect("warm row");
    assert_eq!(warm.state, "present");
}

#[tokio::test]
async fn direct_to_tier_skips_hot_tier() {
    let env = test_env_with(&["hot", "warm"], PlacementMode::DirectToTier, |_| {}).await;
    let receipt = env
        .put_bytes(b"bulk import goes straight to warm", "default")
        .await;

    assert_eq!(receipt.replicas, vec!["warm".to_string()]);
    assert!(
        replicas::get(&env.pool, &receipt.blob_hash, "hot")
            .await
            .expect("query")
            .is_none()
    );
    assert!(env.queue.list(10).await.expect("jobs").is_empty());
}

fn replica_path(env: &localwayback_testing::TestEnv, tier: &str, hash: &str) -> std::path::PathBuf {
    env.dir
        .path()
        .join(tier)
        .join(localwayback_storage::key::blob_key(hash).expect("key"))
}

#[tokio::test]
async fn get_fails_before_streaming_when_every_replica_file_is_gone() {
    use localwayback_storage::StorageError;

    let env = test_env_with(&["hot", "warm"], PlacementMode::SimultaneousFanout, |_| {}).await;
    let data = vec![7u8; 4096];
    let receipt = env.put_bytes(&data, "default").await;

    for tier in ["hot", "warm"] {
        std::fs::remove_file(replica_path(&env, tier, &receipt.blob_hash)).expect("remove");
    }
    match env.router.get(&receipt.blob_hash, None).await {
        Err(StorageError::ReplicaMissing(_)) => {}
        Err(other) => panic!("expected ReplicaMissing, got {other}"),
        Ok(_) => panic!("a blob with no files must not open"),
    }
    // The failed preflight marked both rows, so the answer is stable.
    assert!(matches!(
        env.router.get(&receipt.blob_hash, None).await,
        Err(StorageError::ReplicaMissing(_))
    ));
    assert!(matches!(
        env.router.check_readable(&receipt.blob_hash).await,
        Err(StorageError::ReplicaMissing(_))
    ));
}

#[tokio::test]
async fn get_skips_a_missing_or_short_replica_and_reads_the_good_one() {
    let env = test_env_with(&["hot", "warm"], PlacementMode::SimultaneousFanout, |_| {}).await;
    let data: Vec<u8> = (0..10_000u32).map(|value| (value % 251) as u8).collect();
    let receipt = env.put_bytes(&data, "default").await;

    std::fs::remove_file(replica_path(&env, "hot", &receipt.blob_hash)).expect("remove hot");
    let reader = env.router.get(&receipt.blob_hash, None).await.expect("get");
    let (digests, _, _) = drain_counted(reader).await;
    assert_eq!(digests.blake3_hex, receipt.blob_hash);

    let range = localwayback_storage::ByteRange::new(100, 200).expect("range");
    let mut reader = env
        .router
        .get(&receipt.blob_hash, Some(range))
        .await
        .expect("ranged get");
    let mut bytes = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut bytes)
        .await
        .expect("read");
    assert_eq!(bytes, &data[100..200]);

    // Now truncate the warm copy and restore a short hot copy: neither is whole.
    let hot_path = replica_path(&env, "hot", &receipt.blob_hash);
    std::fs::create_dir_all(hot_path.parent().expect("parent")).expect("dirs");
    std::fs::write(&hot_path, &data[..10]).expect("short hot");
    replicas::set_state(
        &env.pool,
        &receipt.blob_hash,
        "hot",
        localwayback_core::domain::ReplicaState::Present,
        None,
        now_ms(),
    )
    .await
    .expect("present");
    let warm_path = replica_path(&env, "warm", &receipt.blob_hash);
    std::fs::write(&warm_path, &data[..20]).expect("short warm");
    replicas::set_state(
        &env.pool,
        &receipt.blob_hash,
        "warm",
        localwayback_core::domain::ReplicaState::Present,
        None,
        now_ms(),
    )
    .await
    .expect("present");
    assert!(matches!(
        env.router.get(&receipt.blob_hash, None).await,
        Err(localwayback_storage::StorageError::ReplicaMissing(_))
    ));
}
