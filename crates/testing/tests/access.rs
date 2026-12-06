//! Upload ownership, per-user caps and takedown reach, at the service level.

use bytes::Bytes;
use localwayback_core::domain::PlacementMode;
use localwayback_core::repos::{blocked_blobs, items, users};
use localwayback_ingest::{
    CreateUploadRequest, IngestError, IngestRequest, IngestService, UploadActor,
    parse_content_range,
};
use localwayback_testing::test_env_with;

fn request(name: &str, size: u64) -> CreateUploadRequest {
    CreateUploadRequest {
        filename: name.to_string(),
        claimed_mime: None,
        size_hint: Some(size),
        chunk_size: None,
        collection: None,
        tags: Vec::new(),
    }
}

async fn service(
    customize: impl FnOnce(&mut localwayback_core::config::Config),
) -> (localwayback_testing::TestEnv, std::sync::Arc<IngestService>) {
    let env = test_env_with(&["hot"], PlacementMode::HotThenReplicate, customize).await;
    let ingest = IngestService::new(
        env.pool.clone(),
        env.router.clone(),
        &env.config.storage.data_dir,
        env.config.uploads.clone(),
    )
    .expect("ingest");
    (env, ingest)
}

async fn user(env: &localwayback_testing::TestEnv, name: &str) -> UploadActor {
    let id = users::create(&env.pool, name, None, "uploader")
        .await
        .expect("user");
    UploadActor::user(Some(id), name, false)
}

fn body() -> impl futures::Stream<Item = std::io::Result<Bytes>> + Send + Unpin {
    futures::stream::iter(vec![Ok(Bytes::from_static(b"0123456789"))])
}

#[tokio::test]
async fn a_second_writer_cannot_touch_an_upload_session() {
    let (env, ingest) = service(|_| {}).await;
    let alice = user(&env, "alice").await;
    let bob = user(&env, "bob").await;
    let admin = UploadActor::user(None, "root", true);

    let created = ingest
        .create_upload_for(request("a.bin", 10), &alice)
        .await
        .expect("create");
    let id = created.upload_id;
    let owner: Option<String> =
        localwayback_core::db::query_scalar("SELECT user_id FROM uploads WHERE id = ?")
            .bind(&id)
            .fetch_one(&env.pool)
            .await
            .expect("row");
    assert_eq!(owner, alice.user_id, "user_id is recorded on create");

    let range = parse_content_range("bytes 0-9/10").expect("range");
    assert!(matches!(
        ingest.upload_for(&id, &bob).await,
        Err(IngestError::UploadNotFound(_))
    ));
    assert!(matches!(
        ingest.append_chunk_for(&id, &bob, range, body()).await,
        Err(IngestError::UploadNotFound(_))
    ));
    assert!(matches!(
        ingest.complete_upload_for(&id, &bob).await,
        Err(IngestError::UploadNotFound(_))
    ));
    assert!(matches!(
        ingest.abort_upload_for(&id, &bob).await,
        Err(IngestError::UploadNotFound(_))
    ));

    assert!(ingest.upload_for(&id, &admin).await.is_ok(), "admin reads");
    ingest
        .append_chunk_for(&id, &alice, range, body())
        .await
        .expect("owner appends");
    ingest
        .complete_upload_for(&id, &alice)
        .await
        .expect("owner completes");
}

#[tokio::test]
async fn operator_and_legacy_sessions_are_admin_only() {
    let (env, ingest) = service(|_| {}).await;
    let alice = user(&env, "alice").await;
    // No owner: created by the auth-disabled operator or before this change.
    let created = ingest
        .create_upload(request("legacy.bin", 10))
        .await
        .expect("create");
    assert!(matches!(
        ingest.upload_for(&created.upload_id, &alice).await,
        Err(IngestError::UploadNotFound(_))
    ));
    assert!(
        ingest
            .upload_for(&created.upload_id, &UploadActor::system())
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn open_session_cap_counts_only_unfinished_sessions() {
    let (env, ingest) = service(|config| config.uploads.max_open_per_user = 2).await;
    let alice = user(&env, "alice").await;
    let a = ingest
        .create_upload_for(request("1.bin", 10), &alice)
        .await
        .expect("first");
    ingest
        .create_upload_for(request("2.bin", 10), &alice)
        .await
        .expect("second");
    assert!(matches!(
        ingest.create_upload_for(request("3.bin", 10), &alice).await,
        Err(IngestError::TooManyUploads(_))
    ));
    // Aborting frees a slot.
    ingest
        .abort_upload_for(&a.upload_id, &alice)
        .await
        .expect("abort");
    ingest
        .create_upload_for(request("3.bin", 10), &alice)
        .await
        .expect("slot freed");
}

#[tokio::test]
async fn byte_quota_counts_open_and_completed_uploads_at_create_and_complete() {
    let (env, ingest) = service(|config| {
        config.uploads.user_quota_bytes = config.uploads.max_upload_bytes;
    })
    .await;
    let quota = env.config.uploads.user_quota_bytes;
    let alice = user(&env, "alice").await;
    let bob = user(&env, "bob").await;

    // Create-time check: a declared size that cannot fit is refused.
    ingest
        .create_upload_for(request("big.bin", quota - 5), &alice)
        .await
        .expect("fits");
    assert!(matches!(
        ingest
            .create_upload_for(request("more.bin", 10), &alice)
            .await,
        Err(IngestError::QuotaExceeded(_))
    ));
    // Per user: Bob has his own budget.
    ingest
        .create_upload_for(request("bob.bin", 10), &bob)
        .await
        .expect("bob");

    // Complete-time check: a session with no declared size is charged for the
    // bytes it actually holds.
    let open = ingest
        .create_upload_for(
            CreateUploadRequest {
                size_hint: None,
                ..request("open-ended.bin", 0)
            },
            &bob,
        )
        .await
        .expect("open ended");
    let range = parse_content_range("bytes 0-9/10").expect("range");
    ingest
        .append_chunk_for(&open.upload_id, &bob, range, body())
        .await
        .expect("append");
    // Bob already declared 10 bytes elsewhere; shrink the quota under 20 to
    // make completion the failing step.
    localwayback_core::db::query(
        "UPDATE uploads SET size_hint = ? WHERE user_id = ? AND filename = 'bob.bin'",
    )
    .bind(i64::try_from(quota).unwrap_or(i64::MAX))
    .bind(bob.user_id.clone())
    .execute(&env.pool)
    .await
    .expect("inflate");
    assert!(matches!(
        ingest.complete_upload_for(&open.upload_id, &bob).await,
        Err(IngestError::QuotaExceeded(_))
    ));

    // Admins are exempt.
    let admin = UploadActor::user(None, "root", true);
    ingest
        .create_upload_for(request("admin.bin", quota), &admin)
        .await
        .expect("admin exempt");
}

#[tokio::test]
async fn completed_uploads_record_their_owner() {
    let (env, ingest) = service(|_| {}).await;
    let alice = user(&env, "alice").await;
    let created = ingest
        .create_upload_for(request("own.bin", 10), &alice)
        .await
        .expect("create");
    let range = parse_content_range("bytes 0-9/10").expect("range");
    ingest
        .append_chunk_for(&created.upload_id, &alice, range, body())
        .await
        .expect("append");
    let done = ingest
        .complete_upload_for(&created.upload_id, &alice)
        .await
        .expect("complete");
    assert_eq!(
        items::created_by(&env.pool, &done.item_id)
            .await
            .expect("owner"),
        alice.user_id
    );
}

#[tokio::test]
async fn direct_ingest_records_owner_and_counts_usage() {
    let (env, ingest) = service(|_| {}).await;
    let alice = user(&env, "alice").await;
    let reader = Box::pin(std::io::Cursor::new(b"direct bytes".to_vec()));
    let outcome = ingest
        .ingest_direct_for(
            reader,
            IngestRequest {
                size_hint: Some(12),
                ..IngestRequest::new("direct.txt")
            },
            &alice,
        )
        .await
        .expect("direct");
    assert_eq!(
        items::created_by(&env.pool, &outcome.item_id)
            .await
            .expect("owner"),
        alice.user_id
    );
    let used: i64 =
        localwayback_core::db::query_scalar("SELECT used_bytes FROM users WHERE id = ?")
            .bind(alice.user_id.clone())
            .fetch_one(&env.pool)
            .await
            .expect("used");
    assert_eq!(used, 12);
}

#[tokio::test]
async fn a_blocked_blob_cannot_be_ingested_again_until_unblocked() {
    let (env, ingest) = service(|_| {}).await;
    let bytes = b"taken down bytes".to_vec();
    let first = ingest
        .ingest_stream(
            Box::pin(std::io::Cursor::new(bytes.clone())),
            IngestRequest::new("a.txt"),
        )
        .await
        .expect("first ingest");

    let mut tx = env.pool.begin().await.expect("tx");
    blocked_blobs::block_tx(&mut tx, &first.blob_hash, "takedown", None, "admin")
        .await
        .expect("block");
    tx.commit().await.expect("commit");

    let refused = ingest
        .ingest_stream(
            Box::pin(std::io::Cursor::new(bytes.clone())),
            IngestRequest::new("b.txt"),
        )
        .await
        .expect_err("same bytes are refused");
    assert!(matches!(refused, IngestError::BlockedBlob(_)), "{refused}");
    let count = |hash: String| {
        let pool = env.pool.clone();
        async move {
            localwayback_core::db::query_scalar::<i64>(
                "SELECT COUNT(*) FROM items WHERE primary_blob_hash = ?",
            )
            .bind(hash)
            .fetch_one(&pool)
            .await
            .expect("count")
        }
    };
    assert_eq!(count(first.blob_hash.clone()).await, 1, "no second item");

    // Other content is unaffected.
    ingest
        .ingest_stream(
            Box::pin(std::io::Cursor::new(b"something else".to_vec())),
            IngestRequest::new("c.txt"),
        )
        .await
        .expect("other bytes");

    assert!(
        blocked_blobs::unblock(&env.pool, &first.blob_hash)
            .await
            .expect("unblock")
    );
    ingest
        .ingest_stream(
            Box::pin(std::io::Cursor::new(bytes)),
            IngestRequest::new("d.txt"),
        )
        .await
        .expect("allowed after unblock");
    assert_eq!(count(first.blob_hash).await, 2);
}
