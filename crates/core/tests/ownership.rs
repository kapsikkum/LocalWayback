//! Item owner column and the takedown blocklist.

use localwayback_core::config::DatabaseConfig;
use localwayback_core::db;
use localwayback_core::repos::blocked_blobs;
use localwayback_core::repos::items::{self, NewItem};
use localwayback_core::repos::users;
use sqlx::SqlitePool;

async fn pool() -> (tempfile::TempDir, SqlitePool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = db::connect(&DatabaseConfig {
        url: format!("sqlite://{}", dir.path().join("t.db").display()),
        max_connections: 2,
    })
    .await
    .expect("connect");
    db::migrate(&pool).await.expect("migrate");
    (dir, pool)
}

#[tokio::test]
async fn created_by_is_set_once_and_defaults_to_none() {
    let (_dir, pool) = pool().await;
    let first = users::create(&pool, "first", None, "uploader")
        .await
        .expect("user");
    let second = users::create(&pool, "second", None, "uploader")
        .await
        .expect("user");
    let item = NewItem::new("owned", "upload", "upload");
    let id = items::insert(&pool, &item).await.expect("insert");

    assert_eq!(items::created_by(&pool, &id).await.expect("owner"), None);
    items::set_created_by(&pool, &id, &first)
        .await
        .expect("set");
    items::set_created_by(&pool, &id, &second)
        .await
        .expect("second call is a no-op");
    assert_eq!(
        items::created_by(&pool, &id).await.expect("owner"),
        Some(first),
        "an owner is never silently replaced"
    );
    assert_eq!(
        items::created_by(&pool, "01MISSING0000000000000000")
            .await
            .expect("missing"),
        None
    );
}

#[tokio::test]
async fn blocked_blobs_block_list_and_unblock() {
    let (_dir, pool) = pool().await;
    let hash = "a".repeat(64);
    assert!(
        !blocked_blobs::is_blocked(&pool, &hash)
            .await
            .expect("check")
    );

    let mut tx = pool.begin().await.expect("tx");
    blocked_blobs::block_tx(&mut tx, &hash, "notice one", Some("td-1"), "alice")
        .await
        .expect("block");
    blocked_blobs::block_tx(&mut tx, &hash, "notice two", Some("td-2"), "bob")
        .await
        .expect("re-block keeps the first row");
    tx.commit().await.expect("commit");

    assert!(
        blocked_blobs::is_blocked(&pool, &hash)
            .await
            .expect("check")
    );
    let rows = blocked_blobs::list(&pool, 10).await.expect("list");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].reason, "notice one");
    assert_eq!(rows[0].blocked_by, "alice");
    assert_eq!(rows[0].takedown_id.as_deref(), Some("td-1"));

    assert!(blocked_blobs::unblock(&pool, &hash).await.expect("unblock"));
    assert!(!blocked_blobs::unblock(&pool, &hash).await.expect("again"));
    assert!(
        !blocked_blobs::is_blocked(&pool, &hash)
            .await
            .expect("check")
    );
}
