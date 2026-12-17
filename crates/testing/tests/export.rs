//! Export integration tests: BagIt fixity, JSONL metadata, path safety,
//! bounded streaming and failure atomicity.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use localwayback_app::AppState;
use localwayback_core::repos::{blobs, collections, items};
use localwayback_export::{BuildOptions, ExportFormat, ExportScope, ExportService, build};
use localwayback_ingest::IngestService;
use localwayback_server::{ServeSettings, build_app};
use localwayback_testing::{PatternReader, TestEnv, test_env};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tower::ServiceExt;

fn sha256(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

async fn add_item(
    env: &TestEnv,
    title: &str,
    filename: Option<&str>,
    data: &[u8],
    provenance: Option<&str>,
) -> (String, String) {
    let receipt = env.put_bytes(data, "default").await;
    let mut item = items::NewItem::new(title, "upload", "upload");
    item.original_filename = filename.map(str::to_string);
    item.primary_blob_hash = Some(receipt.blob_hash.clone());
    item.size_bytes = Some(data.len() as i64);
    item.mime = Some("text/plain".to_string());
    item.provenance_json = provenance.map(str::to_string);
    let id = items::insert(&env.pool, &item).await.expect("insert item");
    (id, receipt.blob_hash)
}

async fn collection_with(env: &TestEnv, slug: &str, item_ids: &[String]) -> String {
    let id = collections::create(&env.pool, slug, "Small web", None, None, "public")
        .await
        .expect("collection");
    for item_id in item_ids {
        collections::attach_item(&env.pool, item_id, &id)
            .await
            .expect("attach");
    }
    id
}

fn service(env: &TestEnv) -> Arc<ExportService> {
    ExportService::new(
        env.pool.clone(),
        env.router.clone(),
        env.config.storage.data_dir.clone(),
    )
}

fn options(date: &str) -> BuildOptions {
    BuildOptions {
        source_organization: "LocalWayback tests".to_string(),
        bagging_date: Some(date.to_string()),
    }
}

fn walk(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn recurse(base: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).expect("read dir") {
            let entry = entry.expect("entry");
            let path = entry.path();
            let meta = entry.metadata().expect("metadata");
            if meta.is_dir() {
                recurse(base, &path, out);
            } else {
                let rel = path
                    .strip_prefix(base)
                    .expect("relative")
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((rel, std::fs::read(&path).expect("read")));
            }
        }
    }
    let mut out = Vec::new();
    recurse(root, root, &mut out);
    out.sort_by(|left, right| left.0.cmp(&right.0));
    out
}

fn bag_dir(env: &TestEnv, id: &str) -> PathBuf {
    env.config.storage.data_dir.join("exports").join(id)
}

#[tokio::test]
async fn bagit_manifest_fixity_and_determinism() {
    let env = test_env().await;
    let (one, _) = add_item(&env, "One", Some("one.txt"), b"alpha", None).await;
    let (two, _) = add_item(&env, "Two", Some("two.txt"), b"beta-beta", None).await;
    let (three, _) = add_item(&env, "Three", Some("three.txt"), b"gamma-data", None).await;
    let collection = collection_with(&env, "small-web", &[one.clone(), two, three]).await;
    let service = service(&env);
    let scope = ExportScope::Collection {
        id: collection.clone(),
    };

    let first = "01AAAAAAAAAAAAAAAAAAAAAAAA";
    let stats = service
        .build_to_final(
            first,
            &scope,
            ExportFormat::Bagit,
            &options("2026-12-05"),
            None,
        )
        .await
        .expect("bag");
    assert_eq!(stats.items, 3);

    let dir = bag_dir(&env, first);
    let bagit = std::fs::read_to_string(dir.join("bagit.txt")).expect("bagit.txt");
    assert_eq!(
        bagit,
        "BagIt-Version: 1.0\nTag-File-Character-Encoding: UTF-8\n"
    );

    let manifest = std::fs::read_to_string(dir.join("manifest-sha256.txt")).expect("manifest");
    let lines: Vec<&str> = manifest.lines().collect();
    assert_eq!(lines.len(), 4, "3 payloads + provenance.jsonl");
    let mut payload_bytes = 0u64;
    for line in &lines {
        let (expected, path) = line.split_once("  ").expect("manifest line");
        assert!(!path.contains(".."), "unsafe path {path}");
        let data = std::fs::read(dir.join(path)).expect("payload");
        assert_eq!(sha256(&data), expected, "sha256 for {path}");
        payload_bytes += data.len() as u64;
    }

    let info = std::fs::read_to_string(dir.join("bag-info.txt")).expect("bag-info");
    assert!(info.contains("Source-Organization: LocalWayback tests"));
    assert!(info.contains("External-Identifier: localwayback:collection:"));
    assert!(info.contains("Bagging-Date: 2026-12-05"));
    let oxum = info
        .lines()
        .find_map(|line| line.strip_prefix("Payload-Oxum: "))
        .expect("oxum");
    assert_eq!(oxum, format!("{payload_bytes}.{}", lines.len()));

    let tagmanifest =
        std::fs::read_to_string(dir.join("tagmanifest-sha256.txt")).expect("tagmanifest");
    for line in tagmanifest.lines() {
        let (expected, path) = line.split_once("  ").expect("tag manifest line");
        let data = std::fs::read(dir.join(path)).expect("tag file");
        assert_eq!(sha256(&data), expected, "tag sha256 for {path}");
    }

    // Same inputs, fixed date: byte-identical bags apart from directory name.
    let second = "01BBBBBBBBBBBBBBBBBBBBBBBB";
    service
        .build_to_final(
            second,
            &scope,
            ExportFormat::Bagit,
            &options("2026-12-05"),
            None,
        )
        .await
        .expect("second bag");
    let left = walk(&bag_dir(&env, first));
    let right = walk(&bag_dir(&env, second));
    assert_eq!(left, right, "bag output must be deterministic");
}

#[tokio::test]
async fn jsonl_has_required_fields_and_provenance() {
    let env = test_env().await;
    let provenance = r#"{"ia":{"identifier":"deadlists-2004","fetched_at":1700000000}}"#;
    let (one, _) = add_item(
        &env,
        "Dead lists",
        Some("deadlists.txt"),
        b"setlist",
        Some(provenance),
    )
    .await;
    let (two, _) = add_item(&env, "Flyer", Some("flyer.txt"), b"flyer", None).await;
    let (three, _) = add_item(&env, "Notes", Some("notes.txt"), b"notes", None).await;
    let collection = collection_with(&env, "dead", &[one.clone(), two, three]).await;
    let tag = localwayback_core::repos::tags::ensure(&env.pool, "year", "2004")
        .await
        .expect("tag");
    localwayback_core::repos::tags::attach_item(&env.pool, &one, &tag)
        .await
        .expect("attach tag");

    let service = service(&env);
    let id = "01CCCCCCCCCCCCCCCCCCCCCCCC";
    service
        .build_to_final(
            id,
            &ExportScope::Collection { id: collection },
            ExportFormat::Jsonl,
            &options("2026-12-05"),
            None,
        )
        .await
        .expect("jsonl");

    let text = std::fs::read_to_string(bag_dir(&env, id).join("items.jsonl")).expect("jsonl");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3);
    let mut saw_provenance = false;
    for line in lines {
        let value: Value = serde_json::from_str(line).expect("json line");
        for key in [
            "id",
            "title",
            "origin",
            "origin_verified",
            "mime",
            "size",
            "blake3",
            "sha256",
            "source_ref",
            "provenance_json",
            "tags",
            "collections",
            "created_at",
        ] {
            assert!(value.get(key).is_some(), "missing {key}: {line}");
        }
        assert!(value["tags"].is_array());
        assert!(value["collections"].is_array());
        if value["id"] == one {
            assert_eq!(value["tags"][0], "year:2004");
            assert_eq!(value["collections"][0], "dead");
            assert_eq!(
                value["provenance_json"]["ia"]["identifier"],
                "deadlists-2004"
            );
            saw_provenance = true;
        }
    }
    assert!(saw_provenance);
}

#[tokio::test]
async fn hostile_filenames_cannot_escape_data() {
    let env = test_env().await;
    let (one, _) = add_item(&env, "Traversal", Some("../../etc/passwd"), b"first", None).await;
    let (two, _) = add_item(
        &env,
        "Unicode traversal",
        Some("café/../../naughty\nname.txt"),
        b"second",
        None,
    )
    .await;
    let collection = collection_with(&env, "hostile", &[one, two]).await;
    let service = service(&env);
    let id = "01DDDDDDDDDDDDDDDDDDDDDDDD";
    service
        .build_to_final(
            id,
            &ExportScope::Collection { id: collection },
            ExportFormat::Bagit,
            &options("2026-12-05"),
            None,
        )
        .await
        .expect("bag");

    let dir = bag_dir(&env, id);
    for (rel, _) in walk(&dir) {
        assert!(
            !rel.split('/').any(|component| component == ".."),
            "component escaped: {rel}"
        );
        if rel != "bagit.txt"
            && rel != "bag-info.txt"
            && rel != "manifest-sha256.txt"
            && rel != "tagmanifest-sha256.txt"
        {
            assert!(rel.starts_with("data/"), "payload outside data/: {rel}");
        }
    }
    let manifest = std::fs::read_to_string(dir.join("manifest-sha256.txt")).expect("manifest");
    assert!(!manifest.contains(".."));
    assert!(walk(&dir).iter().any(|(rel, _)| rel.contains("passwd")));
}

#[tokio::test]
async fn streams_large_item_in_bounded_chunks() {
    let env = test_env().await;
    let size = 64 * 1024 * 1024u64;
    let receipt = env
        .router
        .put(
            Box::pin(PatternReader::new(size, 7)),
            "default",
            Some(size),
            None,
        )
        .await
        .expect("place large blob");
    assert_eq!(receipt.size_bytes, size);

    let mut item = items::NewItem::new("Large", "upload", "upload");
    item.original_filename = Some("large.bin".to_string());
    item.primary_blob_hash = Some(receipt.blob_hash.clone());
    item.size_bytes = Some(size as i64);
    let item_id = items::insert(&env.pool, &item).await.expect("item");

    let service = service(&env);
    let id = "01EEEEEEEEEEEEEEEEEEEEEEEE";
    let stats = service
        .build_to_final(
            id,
            &ExportScope::Item { id: item_id },
            ExportFormat::Bagit,
            &options("2026-12-05"),
            None,
        )
        .await
        .expect("bag");

    assert!(
        stats.read_chunks >= size / 65536,
        "expected many bounded reads, got {}",
        stats.read_chunks
    );
    assert!(
        stats.max_read_bytes <= 65536,
        "builder asked for {} bytes at once",
        stats.max_read_bytes
    );
    let payload = walk(&bag_dir(&env, id))
        .into_iter()
        .find(|(rel, _)| rel.starts_with("data/items/"))
        .expect("payload");
    assert_eq!(payload.1.len() as u64, size);
}

#[tokio::test]
async fn failed_build_leaves_no_artifact() {
    let env = test_env().await;
    let blake3 = "a".repeat(64);
    let sha256 = "b".repeat(64);
    blobs::upsert(
        &env.pool,
        &blobs::NewBlob {
            blake3_hex: blake3.clone(),
            sha256_hex: sha256,
            size_bytes: 42,
            mime: Some("text/plain".to_string()),
            media_kind: "text".to_string(),
            format_id: None,
        },
        localwayback_core::ids::now_ms(),
    )
    .await
    .expect("blob row");

    let mut item = items::NewItem::new("No replica", "upload", "upload");
    item.original_filename = Some("missing.txt".to_string());
    item.primary_blob_hash = Some(blake3);
    item.size_bytes = Some(42);
    let item_id = items::insert(&env.pool, &item).await.expect("item");

    let service = service(&env);
    let id = "01FFFFFFFFFFFFFFFFFFFFFFFF";
    let result = service
        .build_to_final(
            id,
            &ExportScope::Item { id: item_id },
            ExportFormat::Bagit,
            &options("2026-12-05"),
            None,
        )
        .await;
    assert!(
        result.is_err(),
        "build without a readable replica must fail"
    );
    assert!(!bag_dir(&env, id).exists(), "no artifact in the final path");
    assert!(
        !build::staging_dir(&env.config.storage.data_dir, id).exists(),
        "staging directory was cleaned up"
    );
}

#[tokio::test]
async fn api_reports_unknown_export_as_404() {
    let env = test_env().await;
    let ingest = IngestService::new(
        env.pool.clone(),
        env.router.clone(),
        &env.config.storage.data_dir,
        env.config.uploads.clone(),
    )
    .expect("ingest");
    let state = AppState::new(
        env.pool.clone(),
        env.router.clone(),
        ingest,
        Arc::new(env.config.clone()),
        env.config.storage.data_dir.clone(),
        false,
        Some(env.queue.clone()),
        None,
    );
    let app = build_app(state, &ServeSettings::from_config(&env.config.server));

    let response = app
        .clone()
        .oneshot(
            Request::get("/api/v1/exports/does-not-exist")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap_or_default();
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "body={}",
        String::from_utf8_lossy(&body)
    );

    let response = app
        .oneshot(
            Request::post("/api/v1/exports")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"scope":{"kind":"archive"},"format":"jsonl"}"#,
                ))
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::ACCEPTED);
}
