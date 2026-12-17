//! End-to-end IA ingest tests against a local fixture server. No live calls.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use bytes::Bytes;
use localwayback_core::config::{Config, DatabaseConfig};
use localwayback_core::db;
use localwayback_ia::client::{IaClient, IaClientConfig};
use localwayback_ia::repo;
use localwayback_ia::service::{CdxRequest, IaService, ItemRequest};
use localwayback_ia::warc;
use localwayback_ingest::IngestService;
use localwayback_storage::StorageRouter;
use serde_json::json;
use tempfile::TempDir;

struct Fixture {
    metadata: serde_json::Value,
    files: HashMap<String, Vec<u8>>,
    cdx: Vec<Vec<String>>,
    captures: HashMap<String, Vec<u8>>,
    resume_hits: AtomicUsize,
}

async fn metadata_route(State(state): State<Arc<Fixture>>) -> Response {
    axum::Json(state.metadata.clone()).into_response()
}

async fn download_route(
    State(state): State<Arc<Fixture>>,
    Path((_id, file)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(data) = state.files.get(&file).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let range_start = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("bytes="))
        .and_then(|value| value.split('-').next())
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);

    if file == "resume.bin"
        && range_start == 0
        && state.resume_hits.fetch_add(1, Ordering::SeqCst) == 0
    {
        let half = data.len() / 2;
        let first = Bytes::from(data[..half].to_vec());
        let total = data.len();
        let stream = futures::stream::iter(vec![
            Ok::<Bytes, std::io::Error>(first),
            Err(std::io::Error::new(
                ErrorKind::ConnectionReset,
                "fixture disconnect",
            )),
        ]);
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_LENGTH, total)
            .body(Body::from_stream(stream))
            .expect("response");
    }

    if range_start > 0 {
        let body = data[range_start..].to_vec();
        Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(
                header::CONTENT_RANGE,
                format!("bytes {range_start}-{}/{}", data.len() - 1, data.len()),
            )
            .body(Body::from(body))
            .expect("response")
    } else {
        Response::builder()
            .status(StatusCode::OK)
            .body(Body::from(data))
            .expect("response")
    }
}

async fn cdx_route(
    State(state): State<Arc<Fixture>>,
    axum::extract::Query(params): axum::extract::Query<HashMap<String, String>>,
) -> Response {
    let offset = params
        .get("offset")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    if offset > 0 {
        return axum::Json(json!([])).into_response();
    }
    axum::Json(state.cdx.clone()).into_response()
}

async fn fallback(State(state): State<Arc<Fixture>>, uri: axum::http::Uri) -> Response {
    let path = uri.path();
    let Some(rest) = path.strip_prefix("/web/") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some((timestamp, url)) = rest.split_once("/").and_then(|(ts, rest)| {
        ts.strip_suffix("id_")
            .map(|timestamp| (timestamp.to_string(), rest.to_string()))
    }) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match state.captures.get(&format!("{timestamp} {url}")) {
        Some(data) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html")
            .body(Body::from(data.clone()))
            .expect("response"),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

struct FixtureServer {
    base: String,
    _task: tokio::task::JoinHandle<()>,
}

async fn serve(fixture: Arc<Fixture>) -> FixtureServer {
    let app = Router::new()
        .route("/metadata/{id}", get(metadata_route))
        .route("/download/{id}/{file}", get(download_route))
        .route("/cdx/search/cdx", get(cdx_route))
        .fallback(fallback)
        .with_state(fixture.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("addr");
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    FixtureServer {
        base: format!("http://{address}"),
        _task: task,
    }
}

fn digests(data: &[u8]) -> (String, String, String) {
    use md5::Md5;
    use sha1::Sha1;
    use sha2::Digest;
    let md5 = hex::encode(Md5::digest(data));
    let sha1 = hex::encode(Sha1::digest(data));
    let mut crc = crc32fast::Hasher::new();
    crc.update(data);
    (md5, sha1, format!("{:08x}", crc.finalize()))
}

fn fixture() -> Arc<Fixture> {
    let good = b"good bytes".to_vec();
    let bad = b"bad bytes".to_vec();
    let resume: Vec<u8> = (0..4096u32).map(|value| (value % 251) as u8).collect();
    let (good_md5, good_sha1, good_crc) = digests(&good);
    let (_bad_md5, bad_sha1, _bad_crc) = digests(&bad);
    let (resume_md5, resume_sha1, resume_crc) = digests(&resume);

    let metadata = json!({
        "server": "fixture-server",
        "dir": "/fixture/demo",
        "item_last_updated": 1_700_000_000,
        "files": [
            {"name": "good.txt", "size": good.len().to_string(), "md5": good_md5, "sha1": good_sha1, "crc32": good_crc, "format": "Text"},
            {"name": "bad.txt", "size": bad.len().to_string(), "md5": "00000000000000000000000000000000", "sha1": bad_sha1, "format": "Text"},
            {"name": "resume.bin", "size": resume.len().to_string(), "md5": resume_md5, "sha1": resume_sha1, "crc32": resume_crc, "format": "Data"},
            {"name": "_meta.xml", "size": "10"},
            {"name": "dir/", "size": "0"}
        ],
        "metadata": {
            "identifier": "demo",
            "title": "Fixture item",
            "description": ["A fixture", "for tests"],
            "creator": "Tester",
            "date": "1997-05-08",
            "subject": "testing",
            "licenseurl": "https://creativecommons.org/licenses/by/4.0/",
            "mediatype": "texts",
            "collection": ["fixtures"]
        }
    });

    let mut files = HashMap::new();
    files.insert("good.txt".to_string(), good);
    files.insert("bad.txt".to_string(), bad);
    files.insert("resume.bin".to_string(), resume);

    let cdx = vec![
        vec![
            "timestamp".into(),
            "original".into(),
            "statuscode".into(),
            "mimetype".into(),
            "digest".into(),
            "length".into(),
        ],
        vec![
            "20000101000000".into(),
            "http://example.com/one".into(),
            "200".into(),
            "text/html".into(),
            "sha1:one".into(),
            "10".into(),
        ],
        vec![
            "20010101000000".into(),
            "http://example.com/two".into(),
            "200".into(),
            "text/html".into(),
            "sha1:two".into(),
            "10".into(),
        ],
        vec![
            "20020101000000".into(),
            "http://example.com/three".into(),
            "200".into(),
            "text/html".into(),
            "sha1:three".into(),
            "10".into(),
        ],
        vec![
            "20030101000000".into(),
            "http://example.com/missing".into(),
            "200".into(),
            "text/html".into(),
            "sha1:missing".into(),
            "10".into(),
        ],
        vec![
            "20040101000000".into(),
            "http://example.com/five".into(),
            "404".into(),
            "text/html".into(),
            "sha1:five".into(),
            "10".into(),
        ],
    ];

    let mut captures = HashMap::new();
    for (timestamp, url) in [
        ("20000101000000", "http://example.com/one"),
        ("20010101000000", "http://example.com/two"),
        ("20020101000000", "http://example.com/three"),
        ("20040101000000", "http://example.com/five"),
    ] {
        captures.insert(
            format!("{timestamp} {url}"),
            format!("<html>capture {url}</html>").into_bytes(),
        );
    }

    Arc::new(Fixture {
        metadata,
        files,
        cdx,
        captures,
        resume_hits: AtomicUsize::new(0),
    })
}

struct Env {
    _dir: TempDir,
    service: Arc<IaService>,
    pool: sqlx::AnyPool,
    fixture: Arc<Fixture>,
}

async fn env() -> Env {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config {
        database: DatabaseConfig {
            url: format!("sqlite://{}", dir.path().join("ia.db").display()),
            max_connections: 4,
        },
        ..Config::default()
    };
    config.storage.data_dir = dir.path().join("data");
    config.storage.tiers[0].root = Some(dir.path().join("hot"));
    config.validate().expect("config");
    std::fs::create_dir_all(&config.storage.data_dir).expect("data");
    let pool = db::connect(&config.database).await.expect("connect");
    db::migrate(&pool).await.expect("migrate");
    let router = Arc::new(
        StorageRouter::new(&config.storage, pool.clone(), None)
            .await
            .expect("router"),
    );
    let ingest = IngestService::new(
        pool.clone(),
        router,
        &config.storage.data_dir,
        config.uploads.clone(),
    )
    .expect("ingest");

    let fixture = fixture();
    let server = serve(fixture.clone()).await;
    let client = IaClient::new(IaClientConfig {
        archive_base: server.base.clone(),
        web_base: server.base.clone(),
        per_host_concurrency: 2,
        min_interval: Duration::ZERO,
        max_attempts: 4,
        allow_private_targets: true,
    })
    .expect("client");
    let service = IaService::new(
        Arc::new(client),
        ingest,
        config.storage.data_dir.join("tmp/ia"),
    )
    .expect("service");

    std::mem::forget(server._task);
    Env {
        _dir: dir,
        service,
        pool,
        fixture,
    }
}

fn item_request() -> ItemRequest {
    ItemRequest {
        identifier: "demo".to_string(),
        file_globs: Vec::new(),
        collection: None,
        tags: vec!["project:demo".to_string()],
    }
}

#[tokio::test]
async fn item_ingest_verifies_checksums_and_quarantines_mismatches() {
    let env = env().await;
    let report = env
        .service
        .ingest_item(&item_request())
        .await
        .expect("ingest");
    assert_eq!(report.downloaded, 3);
    assert_eq!(report.verified, 2);
    assert_eq!(report.quarantined, 1);

    let items: i64 =
        localwayback_core::db::query_scalar("SELECT COUNT(*) FROM items WHERE origin = 'ia_item'")
            .fetch_one(&env.pool)
            .await
            .expect("count");
    // three files plus the raw metadata item
    assert_eq!(items, 4);

    let mismatch: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM items WHERE origin_verified = 'mismatch' AND source_path = 'bad.txt'",
    )
    .fetch_one(&env.pool)
    .await
    .expect("mismatch");
    assert_eq!(mismatch, 1);

    let verified: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM items WHERE origin_verified = 'verified' AND source_path IN ('good.txt','resume.bin')",
    )
    .fetch_one(&env.pool)
    .await
    .expect("verified");
    assert_eq!(verified, 2);

    let quarantined: i64 =
        localwayback_core::db::query_scalar("SELECT COUNT(*) FROM quarantine WHERE tier = 'ia'")
            .fetch_one(&env.pool)
            .await
            .expect("quarantine");
    assert_eq!(quarantined, 1);

    let alerts: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM notifications WHERE code = 'ia_checksum_mismatch'",
    )
    .fetch_one(&env.pool)
    .await
    .expect("alerts");
    assert_eq!(alerts, 1);

    let checks: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM origin_checks WHERE item_id IN (SELECT id FROM items WHERE source_path IN ('good.txt','bad.txt','resume.bin'))",
    )
    .fetch_one(&env.pool)
    .await
    .expect("checks");
    assert!(checks >= 7);
}

#[tokio::test]
async fn item_ingest_is_idempotent_and_resumes_downloads() {
    let env = env().await;
    let first = env
        .service
        .ingest_item(&item_request())
        .await
        .expect("first");
    assert_eq!(first.downloaded, 3);

    let second = env
        .service
        .ingest_item(&item_request())
        .await
        .expect("second");
    assert_eq!(second.downloaded, 0);
    assert_eq!(second.skipped, 3);
    assert_eq!(second.metadata_item_id, first.metadata_item_id);

    let items: i64 =
        localwayback_core::db::query_scalar("SELECT COUNT(*) FROM items WHERE origin = 'ia_item'")
            .fetch_one(&env.pool)
            .await
            .expect("count");
    assert_eq!(items, 4, "a re-run must not create duplicate items");

    // The fixture drops the first response halfway through resume.bin.
    assert!(
        env.fixture.resume_hits.load(Ordering::SeqCst) >= 2,
        "the download should have been retried with Range"
    );
    let stored: String = localwayback_core::db::query_scalar(
        "SELECT b.blake3_hex FROM blobs b JOIN items i ON i.primary_blob_hash = b.blake3_hex WHERE i.source_path = 'resume.bin'",
    )
    .fetch_one(&env.pool)
    .await
    .expect("hash");
    assert_eq!(stored.len(), 64);
}

#[tokio::test]
async fn cdx_import_stores_captures_and_resolves_nearest() {
    let env = env().await;
    let report = env
        .service
        .ingest_cdx(&CdxRequest {
            url_pattern: "example.com/*".to_string(),
            from: Some("2000".to_string()),
            to: Some("2005".to_string()),
            limit: Some(100),
            ..CdxRequest::default()
        })
        .await
        .expect("cdx");
    assert_eq!(report.rows, 5);
    assert_eq!(report.inserted, 5);
    assert_eq!(report.payloads, 3);
    assert_eq!(report.missing_payloads, 2);

    let captures: i64 = localwayback_core::db::query_scalar("SELECT COUNT(*) FROM web_captures")
        .fetch_one(&env.pool)
        .await
        .expect("count");
    assert_eq!(captures, 5);

    let with_payload: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM web_captures WHERE payload_present = 1",
    )
    .fetch_one(&env.pool)
    .await
    .expect("payloads");
    assert_eq!(with_payload, 3);

    let keys = localwayback_ia::url_key_variants("http://example.com/three");
    let nearest = repo::nearest(&env.pool, &keys, "20020601000000")
        .await
        .expect("nearest")
        .expect("a capture");
    assert_eq!(nearest.timestamp_14, "20020101000000");

    let fallback = repo::nearest(&env.pool, &keys, "19900101000000")
        .await
        .expect("nearest")
        .expect("a capture");
    assert_eq!(fallback.timestamp_14, "20020101000000");
}

#[tokio::test]
async fn cdx_import_is_idempotent() {
    let env = env().await;
    let request = CdxRequest {
        url_pattern: "example.com/*".to_string(),
        limit: Some(100),
        ..CdxRequest::default()
    };
    env.service.ingest_cdx(&request).await.expect("first");
    let second = env.service.ingest_cdx(&request).await.expect("second");
    assert_eq!(second.inserted, 0);
    let captures: i64 = localwayback_core::db::query_scalar("SELECT COUNT(*) FROM web_captures")
        .fetch_one(&env.pool)
        .await
        .expect("count");
    assert_eq!(captures, 5);
}

#[tokio::test]
async fn malicious_cdx_target_is_rejected_by_the_ssrf_guard() {
    let err = localwayback_ia::ensure_public_url("http://10.0.0.5/secret")
        .await
        .expect_err("private target");
    assert!(matches!(err, localwayback_ia::IaError::PrivateTarget(_)));
}

fn warc_record(uri: &str, body: &str) -> String {
    let content = format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n{body}");
    format!(
        "WARC/1.0\r\nWARC-Type: response\r\nWARC-Target-URI: {uri}\r\nWARC-Date: 1998-11-14T11:47:02Z\r\nContent-Type: application/http; msgtype=response\r\nContent-Length: {}\r\n\r\n{content}\r\n\r\n",
        content.len()
    )
}

#[tokio::test]
async fn warc_import_indexes_responses_with_offsets() {
    use std::io::Write;

    let env = env().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("fixture.warc.gz");
    let first = warc_record("http://example.org/a", "one");
    let second = warc_record("http://example.org/b", "two");
    let third = warc_record("http://example.org/c", "three");
    let expected_second = first.len() as i64;
    let expected_third = (first.len() + second.len()) as i64;
    let file = std::fs::File::create(&path).expect("create");
    let mut encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    encoder
        .write_all(format!("{first}{second}{third}").as_bytes())
        .expect("write");
    encoder.finish().expect("finish");

    let report = env
        .service
        .import_warc(&path, "fixture.warc.gz", None, &[])
        .await
        .expect("import");
    assert_eq!(report.records, 3);
    assert_eq!(report.responses, 3);

    let rows: Vec<(i64, i64)> = localwayback_core::db::query_as(
        "SELECT warc_offset, warc_length FROM web_captures WHERE source_type = 'local_warc' ORDER BY warc_offset",
    )
    .fetch_all(&env.pool)
    .await
    .expect("rows");
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].0, 0);
    assert_eq!(rows[1].0, expected_second);
    assert_eq!(rows[2].0, expected_third);
    assert!(rows.iter().all(|(_, length)| *length > 0));

    let again = env
        .service
        .import_warc(&path, "fixture.warc.gz", None, &[])
        .await
        .expect("re-import");
    assert_eq!(again.item_id, report.item_id, "the WARC item is reused");
    let captures: i64 = localwayback_core::db::query_scalar("SELECT COUNT(*) FROM web_captures")
        .fetch_one(&env.pool)
        .await
        .expect("count");
    assert_eq!(captures, 3, "re-indexing must be idempotent");
    let imports: i64 = localwayback_core::db::query_scalar("SELECT COUNT(*) FROM warc_imports")
        .fetch_one(&env.pool)
        .await
        .expect("imports");
    assert_eq!(imports, 1);
    let _ = warc::read_all(&path).expect("parser still reads the fixture");
}

#[tokio::test]
async fn cross_warc_capture_conflict_keeps_original_offsets() {
    let env = env().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let shared = warc_record("http://example.org/shared", "same");
    let prefix = warc_record("http://example.org/prefix", "other");
    let first_path = dir.path().join("first.warc");
    let second_path = dir.path().join("second.warc");
    std::fs::write(&first_path, &shared).expect("first warc");
    std::fs::write(&second_path, format!("{prefix}{shared}")).expect("second warc");

    let first = env
        .service
        .import_warc(&first_path, "first.warc", None, &[])
        .await
        .expect("first import");
    let second = env
        .service
        .import_warc(&second_path, "second.warc", None, &[])
        .await
        .expect("second import");
    assert_ne!(first.item_id, second.item_id);

    let first_blob: Option<String> =
        localwayback_core::db::query_scalar("SELECT primary_blob_hash FROM items WHERE id = ?")
            .bind(&first.item_id)
            .fetch_one(&env.pool)
            .await
            .expect("first blob");
    let second_blob: Option<String> =
        localwayback_core::db::query_scalar("SELECT primary_blob_hash FROM items WHERE id = ?")
            .bind(&second.item_id)
            .fetch_one(&env.pool)
            .await
            .expect("second blob");
    assert_ne!(first_blob, second_blob);

    let row: (String, Option<String>, i64, i64) = localwayback_core::db::query_as(
        "SELECT warc_item_id, warc_blob_hash, warc_offset, warc_length
         FROM web_captures WHERE original_url = 'http://example.org/shared'",
    )
    .fetch_one(&env.pool)
    .await
    .expect("capture");
    assert_eq!(row.0, first.item_id, "capture stays on the original item");
    assert_eq!(row.1, first_blob, "capture stays on the original blob");
    assert_eq!(row.2, 0, "offsets match the original WARC");
}
