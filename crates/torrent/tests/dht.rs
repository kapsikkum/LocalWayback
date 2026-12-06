//! DHT discovery, node table, rollup, filters, blocklist and consent gate.

use std::sync::Arc;

use localwayback_core::config::Config;
use localwayback_core::ids::now_ms;
use localwayback_ingest::IngestService;
use localwayback_testing::test_env;
use localwayback_torrent::dht::{filter, repo};
use localwayback_torrent::{DhtService, TorrentService, gate};
use sqlx::AnyPool;

async fn torrent_service(env: &localwayback_testing::TestEnv) -> Arc<TorrentService> {
    let ingest = IngestService::new(
        env.pool.clone(),
        env.router.clone(),
        &env.config.storage.data_dir,
        env.config.uploads.clone(),
    )
    .expect("ingest");
    Arc::new(TorrentService::new(env.pool.clone(), ingest))
}

async fn count(pool: &AnyPool, sql: &str) -> i64 {
    localwayback_core::db::query_scalar(sql)
        .fetch_one(pool)
        .await
        .expect("count")
}

#[tokio::test]
async fn config_enable_stays_off_until_torrent_then_dht_ack() {
    let env = test_env().await;
    let mut config = Config::default();
    config.torrents.enabled = true;
    config.torrents.dht_enabled = true;

    assert!(!gate::effective_torrents(&env.pool, &config).await);
    assert!(!gate::effective_dht(&env.pool, &config).await);

    gate::acknowledge_torrents(&env.pool, "test-operator")
        .await
        .expect("torrent ack");
    assert!(gate::effective_torrents(&env.pool, &config).await);
    assert!(
        !gate::effective_dht(&env.pool, &config).await,
        "DHT is a second opt-in"
    );

    gate::acknowledge_dht(&env.pool, "test-operator")
        .await
        .expect("dht ack");
    assert!(gate::effective_dht(&env.pool, &config).await);
    assert_eq!(
        count(
            &env.pool,
            "SELECT COUNT(*) FROM audit_log WHERE action LIKE 'torrents.acknowledge.%'",
        )
        .await,
        2
    );
    let status = gate::status(&env.pool, &config).await.expect("status");
    assert_eq!(status.acknowledged_by.as_deref(), Some("test-operator"));
    assert_eq!(status.dht_acknowledged_by.as_deref(), Some("test-operator"));
}

#[tokio::test]
async fn dht_ack_refuses_before_torrent_ack() {
    let env = test_env().await;
    let error = gate::acknowledge_dht(&env.pool, "operator")
        .await
        .expect_err("must refuse");
    assert!(error.to_string().contains("before the torrent"));
    assert_eq!(
        count(
            &env.pool,
            "SELECT COUNT(*) FROM schema_meta WHERE key = 'dht.acknowledged_at'"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn node_bucket_evicts_the_worst_node() {
    let env = test_env().await;
    let now = now_ms();
    for index in 0..3 {
        repo::store_node(
            &env.pool,
            &format!("{index:040x}"),
            &format!("127.0.0.1:{}", 7000 + index),
            0,
            2,
            now + index,
        )
        .await
        .expect("store node");
    }
    assert_eq!(count(&env.pool, "SELECT COUNT(*) FROM dht_nodes").await, 2);
    assert!(
        repo::node(&env.pool, &format!("{:040x}", 0))
            .await
            .expect("node")
            .is_none(),
        "oldest node is evicted"
    );
}

#[tokio::test]
async fn observations_roll_up_without_double_counting() {
    let env = test_env().await;
    let hash = "a".repeat(40);
    let now = now_ms();
    repo::record_observation(&env.pool, &hash, "n1", "10.0.0.1:1", "announce_peer", now)
        .await
        .expect("observation");
    repo::record_observation(&env.pool, &hash, "n2", "10.0.0.2:2", "get_peers", now + 1)
        .await
        .expect("observation");
    repo::rollup_discoveries(&env.pool).await.expect("rollup");
    let first = localwayback_core::db::query_as::<(i64, String)>(
        "SELECT observations, metadata_state FROM dht_discoveries WHERE info_hash = ?",
    )
    .bind(&hash)
    .fetch_one(&env.pool)
    .await
    .expect("discovery");
    assert_eq!(first.0, 2);
    assert_eq!(first.1, "pending");
    repo::rollup_discoveries(&env.pool)
        .await
        .expect("second rollup");
    let second: i64 = localwayback_core::db::query_scalar(
        "SELECT observations FROM dht_discoveries WHERE info_hash = ?",
    )
    .bind(&hash)
    .fetch_one(&env.pool)
    .await
    .expect("count");
    assert_eq!(second, 2, "rollup recomputes instead of adding");
}

#[tokio::test]
async fn metadata_state_machine_and_blocklist_never_store_names() {
    let env = test_env().await;
    let torrents = torrent_service(&env).await;
    let mut config = Config::default().torrents;
    config.metadata_attempts = 2;
    let service = DhtService::new(env.pool.clone(), torrents, config);
    let hash = "b".repeat(40);
    let now = now_ms();
    repo::record_observation(&env.pool, &hash, "n1", "10.0.0.1:1", "announce_peer", now)
        .await
        .expect("observation");
    repo::rollup_discoveries(&env.pool).await.expect("rollup");

    repo::add_blocklist(&env.pool, &hash, Some("test"), Some("test"))
        .await
        .expect("block");
    let report = service.metadata_batch(10).await.expect("metadata batch");
    assert_eq!(report.blocked, 1);
    let state: String = localwayback_core::db::query_scalar(
        "SELECT metadata_state FROM dht_discoveries WHERE info_hash = ?",
    )
    .bind(&hash)
    .fetch_one(&env.pool)
    .await
    .expect("state");
    assert_eq!(state, "blocked");
    assert_eq!(count(&env.pool, "SELECT COUNT(*) FROM torrents").await, 0);
    assert_eq!(
        count(&env.pool, "SELECT COUNT(*) FROM torrent_files").await,
        0
    );

    let other = "c".repeat(40);
    repo::record_observation(&env.pool, &other, "n1", "10.0.0.3:3", "announce_peer", now)
        .await
        .expect("observation");
    repo::rollup_discoveries(&env.pool).await.expect("rollup");
    let state = repo::record_attempt_failure(&env.pool, &other, "no peers", 2)
        .await
        .expect("attempt 1");
    assert_eq!(state, "pending");
    let state = repo::record_attempt_failure(&env.pool, &other, "no peers", 2)
        .await
        .expect("attempt 2");
    assert_eq!(state, "failed");

    // A fresh observation after failure retries the discovery.
    repo::record_observation(
        &env.pool,
        &other,
        "n2",
        "10.0.0.4:4",
        "announce_peer",
        now + 5_000,
    )
    .await
    .expect("new observation");
    repo::rollup_discoveries(&env.pool).await.expect("rollup");
    let reset = localwayback_core::db::query_as::<(String, i64)>(
        "SELECT metadata_state, attempts FROM dht_discoveries WHERE info_hash = ?",
    )
    .bind(&other)
    .fetch_one(&env.pool)
    .await
    .expect("state");
    assert_eq!(reset, ("pending".to_string(), 0));
}

#[test]
fn filter_rejects_bad_size_name_and_extension() {
    let mut config = Config::default().torrents;
    config.min_size_bytes = 10;
    config.max_size_bytes = 100;
    config.max_files = 2;
    config.extension_deny = vec!["exe".to_string()];
    config.name_exclude = vec!["camrip".to_string()];
    let base = localwayback_torrent::ParsedTorrent {
        info_hash: "d".repeat(40),
        info_hash_v2: None,
        name: "a good release".to_string(),
        total_bytes: 50,
        piece_length: Some(16_384),
        files: vec![localwayback_torrent::model::ParsedFile {
            idx: 0,
            path: "a.zip".to_string(),
            size_bytes: 50,
        }],
        trackers: Vec::new(),
        webseeds: Vec::new(),
        comment: None,
        created_by: None,
        creation_date: None,
        private: false,
        is_hybrid: false,
        kind: "archive".to_string(),
    };
    assert!(filter::evaluate(&config, &base).is_accept());
    let mut bad = base.clone();
    bad.name = "CAMRIP".to_string();
    assert!(!filter::evaluate(&config, &bad).is_accept());
    bad.name = "ok".to_string();
    bad.files[0].path = "a.exe".to_string();
    assert!(!filter::evaluate(&config, &bad).is_accept());
    bad.files[0].path = "a.zip".to_string();
    bad.total_bytes = 5;
    assert!(!filter::evaluate(&config, &bad).is_accept());
}
