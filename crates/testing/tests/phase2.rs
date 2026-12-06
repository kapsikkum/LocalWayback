//! Phase 2 integration tests: uploads, ingest, detection, search, lifecycle and
//! integrity.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use bytes::Bytes;
use localwayback_core::config::PlacementRule;
use localwayback_core::domain::PlacementMode;
use localwayback_core::ids::now_ms;
use localwayback_core::jobs::runner::execute_job;
use localwayback_core::repos::{audit, blobs, items, replicas, trash, uploads};
use localwayback_core::search;
use localwayback_ingest::service::IngestRequest;
use localwayback_ingest::{CreateUploadRequest, IngestService, parse_content_range};
use localwayback_server::{AppState, ServeSettings, build_app};
use localwayback_storage::StorageBackend;
use localwayback_testing::{
    PatternReader, TestEnv, drain_counted, pattern_byte, pattern_digests, test_env_with,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

struct Harness {
    env: TestEnv,
    ingest: Arc<IngestService>,
    app: Router,
}

impl Harness {
    async fn send(&self, request: Request<Body>) -> (StatusCode, Bytes) {
        let response = self.app.clone().oneshot(request).await.expect("request");
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 32 * 1024 * 1024)
            .await
            .unwrap_or_default();
        (status, body)
    }

    async fn json(&self, request: Request<Body>) -> (StatusCode, Value) {
        let (status, body) = self.send(request).await;
        let value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        (status, value)
    }

    async fn get_json(&self, uri: &str) -> (StatusCode, Value) {
        self.json(Request::get(uri).body(Body::empty()).expect("request"))
            .await
    }
}

async fn harness() -> Harness {
    harness_with(&["hot", "warm"], PlacementMode::HotThenReplicate, |_| {}).await
}

async fn harness_with(
    tiers: &[&str],
    mode: PlacementMode,
    customize: impl FnOnce(&mut localwayback_core::config::Config),
) -> Harness {
    let env = test_env_with(tiers, mode, customize).await;
    let ingest = IngestService::new(
        env.pool.clone(),
        env.router.clone(),
        &env.config.storage.data_dir,
        env.config.uploads.clone(),
    )
    .expect("ingest service");
    let state = AppState::new(
        env.pool.clone(),
        env.router.clone(),
        ingest.clone(),
        Arc::new(env.config.clone()),
        env.config.storage.data_dir.clone(),
        false,
        None,
        None,
    );
    let app = build_app(state, &ServeSettings::from_config(&env.config.server));
    Harness { env, ingest, app }
}

fn pattern_chunk(offset: u64, len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|index| pattern_byte(offset + index as u64, seed))
        .collect()
}

fn content_range(start: u64, end: u64, total: u64) -> String {
    format!("bytes {start}-{end}/{total}")
}

async fn upload_via_api(
    harness: &Harness,
    id: &str,
    start: u64,
    end: u64,
    total: u64,
    data: Vec<u8>,
) -> StatusCode {
    let (status, _) = harness
        .send(
            Request::builder()
                .method(Method::PATCH)
                .uri(format!("/api/v1/uploads/{id}"))
                .header(header::CONTENT_RANGE, content_range(start, end, total))
                .body(Body::from(data))
                .expect("request"),
        )
        .await;
    status
}

async fn create_upload(harness: &Harness, filename: &str, size_hint: u64) -> String {
    let (status, value) = harness
        .json(
            Request::post("/api/v1/uploads")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "filename": filename,
                        "size_hint": size_hint,
                        "chunk_size": 4 * 1024 * 1024,
                    }))
                    .expect("json"),
                ))
                .expect("request"),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{value}");
    value["upload_id"].as_str().expect("upload id").to_string()
}

async fn complete_upload(harness: &Harness, id: &str) -> Value {
    let (status, value) = harness
        .json(
            Request::post(format!("/api/v1/uploads/{id}/complete"))
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    value
}

#[tokio::test]
async fn chunked_upload_resumes_after_restart() {
    let harness = harness_with(&["hot", "warm"], PlacementMode::SimultaneousFanout, |_| {}).await;
    let size = 40 * 1024 * 1024u64;
    let chunk = 4 * 1024 * 1024u64;
    let seed = 23u8;
    let id = create_upload(&harness, "big.bin", size).await;

    // First half, then throw away the in-memory service (simulated restart) and
    // continue with a fresh instance over the same database and data dir.
    let mut offset = 0u64;
    for _ in 0..5 {
        let data = pattern_chunk(offset, chunk as usize, seed);
        assert_eq!(
            upload_via_api(&harness, &id, offset, offset + chunk - 1, size, data).await,
            StatusCode::OK
        );
        offset += chunk;
    }
    let restarted = IngestService::new(
        harness.env.pool.clone(),
        harness.env.router.clone(),
        &harness.env.config.storage.data_dir,
        harness.env.config.uploads.clone(),
    )
    .expect("restart service");
    while offset < size {
        let data = pattern_chunk(offset, chunk as usize, seed);
        let stream = futures::stream::iter(vec![Ok(Bytes::from(data))]);
        restarted
            .append_chunk(
                &id,
                parse_content_range(&content_range(offset, offset + chunk - 1, size))
                    .expect("range"),
                stream,
            )
            .await
            .expect("append after restart");
        offset += chunk;
    }

    let completed = complete_upload(&harness, &id).await;
    let item_id = completed["item_id"].as_str().expect("item id");
    let expected = pattern_digests(size, seed);
    assert_eq!(
        completed["blob_hash"].as_str(),
        Some(expected.blake3_hex.as_str())
    );
    assert_eq!(completed["size_bytes"], size);

    let (status, item) = harness.get_json(&format!("/api/v1/items/{item_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        item["primary_blob_hash"].as_str(),
        Some(expected.blake3_hex.as_str())
    );
    assert_eq!(item["size_bytes"], size);

    let blob = blobs::get(&harness.env.pool, &expected.blake3_hex)
        .await
        .expect("blob")
        .expect("exists");
    assert_eq!(u64::try_from(blob.size_bytes).unwrap_or(0), size);
    for tier in ["hot", "warm"] {
        let replica = replicas::get(&harness.env.pool, &expected.blake3_hex, tier)
            .await
            .expect("query")
            .expect("replica");
        assert_eq!(replica.state, "present");
        assert_eq!(replica.bytes_on_disk, Some(size as i64));
    }
    let temp = harness
        .env
        .config
        .uploads
        .temp_dir(&harness.env.config.storage.data_dir)
        .join(format!("{id}.part"));
    assert!(!temp.exists(), "temp upload file must be removed");
}

#[tokio::test]
async fn hundred_files_with_duplicates_dedupe_by_content() {
    let harness = harness().await;
    let mut contents = Vec::new();
    for index in 0..80u32 {
        contents.push(format!("unique file body {index}").into_bytes());
    }
    let duplicates: Vec<Vec<u8>> = contents.iter().take(20).cloned().collect();
    let all: Vec<Vec<u8>> = contents.iter().chain(duplicates.iter()).cloned().collect();

    for (index, data) in all.iter().enumerate() {
        harness
            .ingest
            .ingest_stream(
                Box::pin(std::io::Cursor::new(data.clone())),
                IngestRequest {
                    size_hint: Some(data.len() as u64),
                    ..IngestRequest::new(format!("file-{index}.txt"))
                },
            )
            .await
            .expect("ingest");
    }

    assert_eq!(blobs::count(&harness.env.pool).await.expect("blobs"), 80);
    assert_eq!(items::count(&harness.env.pool).await.expect("items"), 100);
}

#[tokio::test]
async fn concurrent_complete_creates_one_item_and_replica_set() {
    let harness = harness_with(&["hot", "warm"], PlacementMode::SimultaneousFanout, |_| {}).await;
    let created = harness
        .ingest
        .create_upload(CreateUploadRequest {
            filename: "concurrent.txt".to_string(),
            claimed_mime: Some("text/plain".to_string()),
            size_hint: Some(11),
            chunk_size: Some(64 * 1024),
            collection: None,
            tags: Vec::new(),
        })
        .await
        .expect("create");
    let data = b"hello world".to_vec();
    harness
        .ingest
        .append_chunk(
            &created.upload_id,
            parse_content_range("bytes 0-10/11").expect("range"),
            futures::stream::iter(vec![Ok(Bytes::from(data))]),
        )
        .await
        .expect("append");

    let (a, b) = tokio::join!(
        harness.ingest.complete_upload(&created.upload_id),
        harness.ingest.complete_upload(&created.upload_id)
    );
    let a = a.expect("first complete");
    let b = b.expect("second complete");
    assert_eq!(a.item_id, b.item_id);
    assert_eq!(items::count(&harness.env.pool).await.expect("items"), 1);
    assert_eq!(blobs::count(&harness.env.pool).await.expect("blobs"), 1);
    let candidates = replicas::read_candidates(&harness.env.pool, &a.blob_hash)
        .await
        .expect("replicas");
    assert_eq!(candidates.len(), 2);
}

#[tokio::test]
async fn hostile_filenames_are_stored_as_metadata_only() {
    let harness = harness().await;
    let names = [
        "../../etc/passwd".to_string(),
        "nul\0name.txt".to_string(),
        "x".repeat(10_000),
    ];
    for (index, name) in names.iter().enumerate() {
        let upload = harness
            .ingest
            .create_upload(CreateUploadRequest {
                filename: name.clone(),
                claimed_mime: None,
                size_hint: Some(4),
                chunk_size: Some(64 * 1024),
                collection: None,
                tags: Vec::new(),
            })
            .await
            .expect("create");
        harness
            .ingest
            .append_chunk(
                &upload.upload_id,
                parse_content_range("bytes 0-3/4").expect("range"),
                futures::stream::iter(vec![Ok(Bytes::from(format!("d{index:03}").into_bytes()))]),
            )
            .await
            .expect("append");
        let completed = harness
            .ingest
            .complete_upload(&upload.upload_id)
            .await
            .expect("complete");
        let item = items::get(&harness.env.pool, &completed.item_id)
            .await
            .expect("item")
            .expect("exists");
        let filename = item.original_filename.unwrap_or_default();
        assert!(!filename.contains('/'));
        assert!(!filename.contains('\\'));
        assert!(!filename.contains('\0'));
        assert!(filename.chars().count() <= 255);
        assert!(!name.contains('\0') || !filename.contains('\0'));
    }

    let temp_dir = harness
        .env
        .config
        .uploads
        .temp_dir(&harness.env.config.storage.data_dir);
    let mut entries = std::fs::read_dir(&temp_dir).expect("temp dir");
    assert!(entries.next().is_none(), "temp files must be cleaned up");
}

#[tokio::test]
async fn fts_search_facets_and_reindex_are_stable() {
    let harness = harness().await;
    let (status, collection) = harness
        .json(
            Request::post("/api/v1/collections")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({"slug": "space", "name": "Space"})).expect("json"),
                ))
                .expect("request"),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{collection}");
    let collection_id = collection["id"]
        .as_str()
        .expect("collection id")
        .to_string();

    let items_data = [
        (
            "apollo-11.txt",
            "Apollo 11 Moon Landing",
            vec!["year:1969", "medium:video"],
            true,
        ),
        (
            "apollo-13.txt",
            "Apollo 13 Failure Report",
            vec!["year:1970"],
            false,
        ),
        ("zine.txt", "Zine Scan", vec!["medium:zine"], false),
    ];
    let mut ids = Vec::new();
    for (filename, title, tags, in_collection) in items_data {
        let outcome = harness
            .ingest
            .ingest_stream(
                Box::pin(std::io::Cursor::new(
                    format!("body of {title}").into_bytes(),
                )),
                IngestRequest {
                    title: Some(title.to_string()),
                    collection_id: if in_collection {
                        Some(collection_id.clone())
                    } else {
                        None
                    },
                    tags: tags.into_iter().map(str::to_string).collect(),
                    ..IngestRequest::new(filename)
                },
            )
            .await
            .expect("ingest");
        ids.push(outcome.item_id);
    }

    let (status, first) = harness.get_json("/api/v1/search?q=apollo").await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["total"], 2);
    assert_eq!(first["items"].as_array().map(|a| a.len()), Some(2));
    let origins = first["facets"]["origins"].as_array().expect("origins");
    assert!(
        origins
            .iter()
            .any(|facet| facet["key"] == "upload" && facet["count"] == 2)
    );
    let tags = first["facets"]["tags"].as_array().expect("tags");
    assert!(
        tags.iter()
            .any(|facet| facet["key"] == "year:1969" && facet["count"] == 1)
    );

    let (status, filtered) = harness
        .get_json("/api/v1/search?q=apollo&tag=year:1969")
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(filtered["total"], 1);
    assert_eq!(filtered["items"][0]["id"], ids[0]);

    let (status, by_collection) = harness
        .get_json("/api/v1/search?q=apollo&collection=space")
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(by_collection["total"], 1);

    let before = first;
    assert!(search::reindex(&harness.env.pool).await.expect("reindex") >= 3);
    let (status, after) = harness.get_json("/api/v1/search?q=apollo").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(after["total"], before["total"]);
    let before_ids: Vec<&str> = before["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|item| item["id"].as_str())
        .collect();
    let after_ids: Vec<&str> = after["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|item| item["id"].as_str())
        .collect();
    assert_eq!(before_ids, after_ids);
    assert_eq!(after["facets"], before["facets"]);
}

#[tokio::test]
async fn items_collections_tags_crud_and_cursor_pagination() {
    let harness = harness().await;
    let (status, collection) = harness
        .json(
            Request::post("/api/v1/collections")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({"slug": "zines", "name": "Zines"})).expect("json"),
                ))
                .expect("request"),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{collection}");
    let collection_id = collection["id"].as_str().expect("id").to_string();

    let (status, child) = harness
        .json(
            Request::post("/api/v1/collections")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "slug": "zines-1998",
                        "name": "Zines 1998",
                        "parent": "zines"
                    }))
                    .expect("json"),
                ))
                .expect("request"),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{child}");

    let mut ids = Vec::new();
    for index in 0..3 {
        let outcome = harness
            .ingest
            .ingest_stream(
                Box::pin(std::io::Cursor::new(format!("item {index}").into_bytes())),
                IngestRequest {
                    collection_id: Some(collection_id.clone()),
                    tags: vec!["year:1998".to_string()],
                    ..IngestRequest::new(format!("item-{index}.txt"))
                },
            )
            .await
            .expect("ingest");
        ids.push(outcome.item_id);
    }

    let (status, page) = harness
        .get_json("/api/v1/items?limit=2&tag=year:1998")
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["items"].as_array().map(|a| a.len()), Some(2));
    let cursor = page["next_cursor"].as_str().expect("cursor");
    let (status, page2) = harness
        .get_json(&format!(
            "/api/v1/items?limit=2&tag=year:1998&cursor={cursor}"
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page2["items"].as_array().map(|a| a.len()), Some(1));

    let (status, filtered) = harness
        .get_json("/api/v1/items?collection=zines&origin=upload")
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(filtered["items"].as_array().map(|a| a.len()), Some(3));

    let (status, by_kind) = harness.get_json("/api/v1/items?media_kind=text").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(by_kind["items"].as_array().map(|a| a.len()), Some(3));

    let (status, by_date) = harness
        .get_json(&format!("/api/v1/items?from=0&to={}", now_ms() + 60_000))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(by_date["items"].as_array().map(|a| a.len()), Some(3));

    let (status, patched) = harness
        .json(
            Request::patch(format!("/api/v1/items/{}", ids[0]))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({"title": "Renamed item", "visibility": "unlisted"}))
                        .expect("json"),
                ))
                .expect("request"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["title"], "Renamed item");
    assert_eq!(patched["visibility"], "unlisted");

    let (status, _) = harness
        .send(
            Request::post(format!("/api/v1/items/{}/pin", ids[1]))
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(
        items::get(&harness.env.pool, &ids[1])
            .await
            .expect("item")
            .expect("exists")
            .pinned
            .0
    );

    let (status, _) = harness
        .send(
            Request::delete(format!("/api/v1/items/{}", ids[2]))
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(
        items::get(&harness.env.pool, &ids[2])
            .await
            .expect("item")
            .expect("row")
            .deleted_at
            .is_some()
    );

    let (status, tag_list) = harness.get_json("/api/v1/tags?namespace=year").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(tag_list["tags"][0]["namespace"], "year");
    assert_eq!(tag_list["tags"][0]["value"], "1998");
    // One of the three items was soft-deleted above; deleted items no longer count.
    assert_eq!(tag_list["tags"][0]["count"], 2);
}

#[tokio::test]
async fn direct_multipart_upload_and_size_limit() {
    let harness = harness_with(&["hot"], PlacementMode::HotThenReplicate, |config| {
        config.uploads.max_direct_bytes = 1024;
    })
    .await;
    let boundary = "lw-boundary";
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\nDirect upload\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"tags\"\r\n\r\nyear:2001\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"note.txt\"\r\nContent-Type: text/plain\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(b"hello direct upload");
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let (status, value) = harness
        .json(
            Request::post("/api/v1/items")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(body.clone()))
                .expect("request"),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{value}");
    let item_id = value["item_id"].as_str().expect("item id").to_string();
    let (status, item) = harness.get_json(&format!("/api/v1/items/{item_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item["title"], "Direct upload");
    assert_eq!(item["tags"][0], "year:2001");
    assert_eq!(item["mime"], "text/plain");
    assert_eq!(item["mime_claimed"], "text/plain");

    let big = multipart_form(
        boundary,
        "Too big",
        "year:2001",
        "big.bin",
        &vec![b'x'; 4096],
    );
    let (status, _) = harness
        .send(
            Request::post("/api/v1/items")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(big))
                .expect("request"),
        )
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn upload_sweep_expires_stale_sessions() {
    let harness = harness().await;
    let created = harness
        .ingest
        .create_upload(CreateUploadRequest {
            filename: "stale.txt".to_string(),
            claimed_mime: None,
            size_hint: Some(3),
            chunk_size: Some(64 * 1024),
            collection: None,
            tags: Vec::new(),
        })
        .await
        .expect("create");
    harness
        .ingest
        .append_chunk(
            &created.upload_id,
            parse_content_range("bytes 0-2/3").expect("range"),
            futures::stream::iter(vec![Ok(Bytes::from(b"abc".to_vec()))]),
        )
        .await
        .expect("append");
    localwayback_core::db::query("UPDATE uploads SET expires_at = ? WHERE id = ?")
        .bind(now_ms() - 1_000)
        .bind(&created.upload_id)
        .execute(&harness.env.pool)
        .await
        .expect("expire");
    let report = harness.ingest.sweep_uploads().await.expect("sweep");
    assert_eq!(report.expired, 1);
    let record = uploads::get(&harness.env.pool, &created.upload_id)
        .await
        .expect("get")
        .expect("row");
    assert_eq!(record.state, "expired");
    assert!(!std::path::Path::new(&record.temp_path).exists());
}

#[tokio::test]
async fn watermark_eviction_uses_trash_and_purges_after_retention() {
    let harness = harness_with(
        &["hot", "warm"],
        PlacementMode::SimultaneousFanout,
        |config| {
            config.storage.trash_retention_days = 0;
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

    let pinned = harness
        .ingest
        .ingest_stream(
            Box::pin(std::io::Cursor::new(vec![b'P'; 400])),
            IngestRequest::new("pinned.bin"),
        )
        .await
        .expect("pinned");
    items::set_pinned(&harness.env.pool, &pinned.item_id, true)
        .await
        .expect("pin");
    let unpinned = harness
        .ingest
        .ingest_stream(
            Box::pin(std::io::Cursor::new(vec![b'U'; 400])),
            IngestRequest::new("unpinned.bin"),
        )
        .await
        .expect("unpinned");
    let single = harness
        .ingest
        .ingest_stream(
            Box::pin(std::io::Cursor::new(vec![b'S'; 400])),
            IngestRequest {
                placement_key: Some("hot_only".to_string()),
                ..IngestRequest::new("single.bin")
            },
        )
        .await
        .expect("single");

    let report = harness
        .env
        .router
        .evict_to_watermark("hot")
        .await
        .expect("evict");
    assert_eq!(report.evicted, 1, "only the unpinned multi-replica blob");
    assert_eq!(
        replicas::get(&harness.env.pool, &pinned.blob_hash, "hot")
            .await
            .expect("query")
            .expect("row")
            .state,
        "present"
    );
    assert_eq!(
        replicas::get(&harness.env.pool, &single.blob_hash, "hot")
            .await
            .expect("query")
            .expect("row")
            .state,
        "present"
    );
    assert_eq!(
        replicas::get(&harness.env.pool, &unpinned.blob_hash, "hot")
            .await
            .expect("query")
            .expect("row")
            .state,
        "missing"
    );

    let expired = trash::expired(&harness.env.pool, now_ms(), 10)
        .await
        .expect("trash");
    assert_eq!(expired.len(), 1);
    let trash_key = expired[0].trash_key.clone();
    let backend = localwayback_storage::local::LocalFsBackend::new(
        "hot",
        &harness.env.config.storage.tiers[0]
            .root
            .clone()
            .expect("root"),
    )
    .expect("backend");
    assert!(backend.head(&trash_key).await.expect("head").is_some());
    assert!(
        backend
            .head(&localwayback_storage::blob_key(&unpinned.blob_hash).expect("key"))
            .await
            .expect("head")
            .is_none()
    );

    harness
        .env
        .queue
        .enqueue("blob_gc", &json!({"trash_limit": 10}), 10)
        .await
        .expect("enqueue gc");
    let gc = harness
        .env
        .queue
        .claim("blob_gc", 1)
        .await
        .expect("claim")
        .expect("gc job");
    let handler = harness.env.registry.get("blob_gc").expect("handler");
    execute_job(
        harness.env.queue.clone(),
        handler,
        gc.clone(),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(
        harness
            .env
            .queue
            .get(&gc.id)
            .await
            .expect("get")
            .expect("row")
            .status,
        "succeeded"
    );
    assert!(backend.head(&trash_key).await.expect("head").is_none());
    assert_eq!(
        harness.env.router.trash_pending().await.expect("pending"),
        0
    );
}

#[tokio::test]
async fn scrub_detects_corruption_and_heals_from_second_replica() {
    let harness = harness_with(&["hot", "warm"], PlacementMode::SimultaneousFanout, |_| {}).await;
    let data = b"scrub me carefully".repeat(200);
    let outcome = harness
        .ingest
        .ingest_stream(
            Box::pin(std::io::Cursor::new(data.clone())),
            IngestRequest::new("scrub.bin"),
        )
        .await
        .expect("ingest");

    let hot_replica = replicas::get(&harness.env.pool, &outcome.blob_hash, "hot")
        .await
        .expect("query")
        .expect("row");
    let hot_root = harness.env.config.storage.tiers[0]
        .root
        .clone()
        .expect("root");
    let hot_path = hot_root.join(&hot_replica.backend_key);
    tokio::fs::write(&hot_path, vec![0xFFu8; data.len()])
        .await
        .expect("corrupt");
    assert!(
        !harness
            .env
            .router
            .verify_replica(&outcome.blob_hash, "hot")
            .await
            .expect("verify")
    );

    // Reset the replica to present so the scrub job rediscovers the corruption
    // (verify_replica marked it corrupt above).
    replicas::set_state(
        &harness.env.pool,
        &outcome.blob_hash,
        "hot",
        localwayback_core::domain::ReplicaState::Present,
        None,
        now_ms(),
    )
    .await
    .expect("reset");

    harness
        .env
        .queue
        .enqueue(
            "scrub_blobs",
            &json!({"tier": "hot", "sample_pct": 100, "limit": 10}),
            10,
        )
        .await
        .expect("enqueue scrub");
    let scrub = harness
        .env
        .queue
        .claim("scrub_blobs", 1)
        .await
        .expect("claim")
        .expect("scrub job");
    let handler = harness.env.registry.get("scrub_blobs").expect("handler");
    execute_job(
        harness.env.queue.clone(),
        handler,
        scrub.clone(),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(
        harness
            .env
            .queue
            .get(&scrub.id)
            .await
            .expect("get")
            .expect("row")
            .status,
        "succeeded"
    );
    assert_eq!(
        replicas::get(&harness.env.pool, &outcome.blob_hash, "hot")
            .await
            .expect("query")
            .expect("row")
            .state,
        "corrupt"
    );

    let heal = harness
        .env
        .queue
        .claim("blob_heal", 1)
        .await
        .expect("claim")
        .expect("heal job");
    let handler = harness.env.registry.get("blob_heal").expect("handler");
    execute_job(
        harness.env.queue.clone(),
        handler,
        heal.clone(),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(
        harness
            .env
            .queue
            .get(&heal.id)
            .await
            .expect("get")
            .expect("row")
            .status,
        "succeeded"
    );
    assert!(
        harness
            .env
            .router
            .verify_replica(&outcome.blob_hash, "hot")
            .await
            .expect("verify")
    );
    assert!(
        harness
            .env
            .router
            .verify_replica(&outcome.blob_hash, "warm")
            .await
            .expect("verify")
    );
}

#[tokio::test]
async fn doctor_fix_adopts_orphan_and_audits() {
    let harness = harness_with(&["hot"], PlacementMode::HotThenReplicate, |_| {}).await;
    let data = b"orphan bytes".to_vec();
    let hash = blake3::hash(&data).to_hex().to_string();
    let key = localwayback_storage::blob_key(&hash).expect("key");
    let root = harness.env.config.storage.tiers[0]
        .root
        .clone()
        .expect("root");
    let path = root.join(&key);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("dirs");
    }
    std::fs::write(&path, &data).expect("orphan");

    // A second file lives at a content-addressed path whose hash does not match
    // its bytes: it must be quarantined, not adopted.
    let wrong_hash = blake3::hash(b"other content").to_hex().to_string();
    let wrong_key = localwayback_storage::blob_key(&wrong_hash).expect("key");
    let wrong_path = root.join(&wrong_key);
    if let Some(parent) = wrong_path.parent() {
        std::fs::create_dir_all(parent).expect("dirs");
    }
    std::fs::write(&wrong_path, b"wrong bytes").expect("mismatch");

    let report =
        localwayback_storage::reconcile_tier(&harness.env.pool, &harness.env.router, "hot", true)
            .await
            .expect("reconcile");
    assert_eq!(report.adopted, 1, "{report:?}");
    assert_eq!(report.quarantined, 1);
    assert!(
        blobs::get(&harness.env.pool, &hash)
            .await
            .expect("blob")
            .is_some()
    );
    assert_eq!(
        replicas::get(&harness.env.pool, &hash, "hot")
            .await
            .expect("query")
            .expect("row")
            .state,
        "present"
    );
    assert!(
        !items::find_by_blob(&harness.env.pool, &hash)
            .await
            .expect("items")
            .is_empty()
    );
    assert!(
        !localwayback_core::repos::quarantine::open(&harness.env.pool, 10)
            .await
            .expect("quarantine")
            .is_empty()
    );
    let audit = audit::recent(&harness.env.pool, 20).await.expect("audit");
    assert!(audit.iter().any(|entry| entry.action == "doctor.adopt"));
    assert!(
        audit
            .iter()
            .any(|entry| entry.action == "doctor.quarantine")
    );
}

#[tokio::test]
async fn eight_parallel_uploads_do_not_corrupt_each_other() {
    let harness = harness_with(&["hot", "warm"], PlacementMode::SimultaneousFanout, |_| {}).await;
    let size = 8 * 1024 * 1024u64;
    let mut uploads_created = Vec::new();
    for index in 0..8u8 {
        let created = harness
            .ingest
            .create_upload(CreateUploadRequest {
                filename: format!("parallel-{index}.bin"),
                claimed_mime: None,
                size_hint: Some(size),
                chunk_size: Some(size),
                collection: None,
                tags: Vec::new(),
            })
            .await
            .expect("create");
        uploads_created.push(created.upload_id);
    }

    let completions =
        futures::future::join_all(uploads_created.iter().enumerate().map(|(index, id)| {
            let ingest = harness.ingest.clone();
            let id = id.clone();
            async move {
                let data = PatternReader::new(size, index as u8);
                let stream = tokio_stream_reader(data);
                ingest
                    .append_chunk(
                        &id,
                        parse_content_range(&content_range(0, size - 1, size)).expect("range"),
                        stream,
                    )
                    .await
                    .expect("append");
                ingest.complete_upload(&id).await.expect("complete")
            }
        }))
        .await;

    assert_eq!(items::count(&harness.env.pool).await.expect("items"), 8);
    assert_eq!(blobs::count(&harness.env.pool).await.expect("blobs"), 8);
    for (index, completed) in completions.iter().enumerate() {
        let expected = pattern_digests(size, index as u8);
        assert_eq!(completed.blob_hash, expected.blake3_hex);
        let (digests, _, _) = drain_counted(
            harness
                .env
                .router
                .get(&completed.blob_hash, None)
                .await
                .expect("get"),
        )
        .await;
        assert_eq!(digests.blake3_hex, expected.blake3_hex);
    }
}

/// Convert a `PatternReader` into a stream of 64 KiB `Bytes` frames.
fn tokio_stream_reader(
    mut reader: PatternReader,
) -> impl futures::Stream<Item = std::io::Result<Bytes>> + Unpin {
    let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<Bytes>>(4);
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            match reader.read(&mut buffer).await {
                Ok(0) => break,
                Ok(n) => {
                    if tx
                        .send(Ok(Bytes::copy_from_slice(&buffer[..n])))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(err) => {
                    let _ = tx.send(Err(err)).await;
                    break;
                }
            }
        }
    });
    tokio_stream::wrappers::ReceiverStream::new(rx)
}

#[tokio::test]
async fn tier_migrate_enqueues_and_deletes_after_commit() {
    let harness = harness_with(
        &["hot", "warm"],
        PlacementMode::HotThenReplicate,
        |config| {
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
    let outcome = harness
        .ingest
        .ingest_stream(
            Box::pin(std::io::Cursor::new(b"old bytes".to_vec())),
            IngestRequest {
                placement_key: Some("hot_only".to_string()),
                ..IngestRequest::new("old.bin")
            },
        )
        .await
        .expect("ingest");
    assert!(
        replicas::get(&harness.env.pool, &outcome.blob_hash, "warm")
            .await
            .expect("query")
            .is_none()
    );

    harness
        .env
        .queue
        .enqueue(
            "tier_migrate",
            &json!({
                "source_tier": "hot",
                "target_tier": "warm",
                "older_than_days": 0,
                "limit": 10,
                "delete_source": true,
            }),
            10,
        )
        .await
        .expect("enqueue migrate");
    let migrate = harness
        .env
        .queue
        .claim("tier_migrate", 1)
        .await
        .expect("claim")
        .expect("migrate job");
    let handler = harness.env.registry.get("tier_migrate").expect("handler");
    execute_job(
        harness.env.queue.clone(),
        handler,
        migrate.clone(),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(
        harness
            .env
            .queue
            .get(&migrate.id)
            .await
            .expect("get")
            .expect("row")
            .status,
        "succeeded"
    );

    let replicate = harness
        .env
        .queue
        .claim("tier_replicate", 1)
        .await
        .expect("claim")
        .expect("replicate job");
    let handler = harness.env.registry.get("tier_replicate").expect("handler");
    execute_job(
        harness.env.queue.clone(),
        handler,
        replicate.clone(),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(
        harness
            .env
            .queue
            .get(&replicate.id)
            .await
            .expect("get")
            .expect("row")
            .status,
        "succeeded"
    );
    assert_eq!(
        replicas::get(&harness.env.pool, &outcome.blob_hash, "warm")
            .await
            .expect("query")
            .expect("row")
            .state,
        "present"
    );
    assert_eq!(
        replicas::get(&harness.env.pool, &outcome.blob_hash, "hot")
            .await
            .expect("query")
            .expect("row")
            .state,
        "missing"
    );
}

fn multipart_form(boundary: &str, title: &str, tag: &str, filename: &str, data: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\n{title}\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"tags\"\r\n\r\n{tag}\r\n")
            .as_bytes(),
    );
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}
