//! Phase 3 integration: full HTTP app, real upload, reader pages, search and
//! ranged downloads.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use localwayback_core::domain::PlacementMode;
use localwayback_ingest::IngestService;
use localwayback_server::{AppState, ServeSettings, build_app};
use localwayback_testing::test_env_with;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

struct HttpResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }
}

async fn http(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, String)],
    body: &[u8],
) -> HttpResponse {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if !body.is_empty() || method == "POST" || method == "PATCH" {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await.expect("write");
    stream.write_all(body).await.expect("write body");
    stream.flush().await.expect("flush");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.expect("read");
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("header terminator");
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut body = raw[split + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u16>().ok())
        .expect("status");
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    if let Some(length) = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
    {
        body.truncate(length);
    }
    HttpResponse {
        status,
        headers,
        body,
    }
}

fn json(body: &[u8]) -> Value {
    serde_json::from_slice(body).expect("json response")
}

async fn boot() -> (
    std::net::SocketAddr,
    CancellationToken,
    tokio::task::JoinHandle<()>,
    tempfile::TempDir,
) {
    let env = test_env_with(&["hot"], PlacementMode::HotThenReplicate, |_| {}).await;
    let ingest = IngestService::new(
        env.pool.clone(),
        env.router.clone(),
        &env.config.storage.data_dir,
        env.config.uploads.clone(),
    )
    .expect("ingest");
    let config = Arc::new(env.config.clone());
    let state = AppState::new(
        env.pool.clone(),
        env.router.clone(),
        ingest,
        config.clone(),
        env.config.storage.data_dir.clone(),
        false,
        Some(env.queue.clone()),
        None,
    );
    let app = build_app(state, &ServeSettings::from_config(&env.config.server));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let shutdown = CancellationToken::new();
    let token = shutdown.clone();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move { token.cancelled().await })
            .await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    (addr, shutdown, handle, env.dir)
}

async fn upload(addr: std::net::SocketAddr, filename: &str, bytes: &[u8]) -> String {
    let create = http(
        addr,
        "POST",
        "/api/v1/uploads",
        &[("content-type", "application/json".to_string())],
        format!(
            "{{\"filename\":{filename:?},\"size_hint\":{},\"claimed_mime\":\"text/plain\"}}",
            bytes.len()
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(create.status, 201, "{}", create.text());
    let upload = json(&create.body);
    let id = upload["upload_id"].as_str().expect("upload id").to_string();

    let patch = http(
        addr,
        "PATCH",
        &format!("/api/v1/uploads/{id}"),
        &[(
            "content-range",
            format!("bytes 0-{}/{}", bytes.len() - 1, bytes.len()),
        )],
        bytes,
    )
    .await;
    assert_eq!(patch.status, 200, "{}", patch.text());

    let complete = http(
        addr,
        "POST",
        &format!("/api/v1/uploads/{id}/complete"),
        &[],
        &[],
    )
    .await;
    assert_eq!(complete.status, 200, "{}", complete.text());
    json(&complete.body)["item_id"]
        .as_str()
        .expect("item id")
        .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reader_pages_search_and_ranged_downloads() {
    let (addr, shutdown, handle, _dir) = boot().await;
    let payload = b"hello phase three";
    let item_id = upload(addr, "phase3 smoke.txt", payload).await;

    // The item page renders real row data.
    let page = http(addr, "GET", &format!("/items/{item_id}"), &[], &[]).await;
    assert_eq!(page.status, 200, "{}", page.text());
    let html = page.text();
    assert!(html.contains("phase3 smoke.txt"), "{html}");
    assert!(html.contains(">upload</span>"), "origin badge missing");
    assert!(html.contains("17 B"), "size missing: {html}");
    assert!(html.contains("data-theme=\"light\""), "chrome missing");
    assert!(
        !html.contains("Grateful Dead live at Barton Hall"),
        "fixture leaked"
    );

    // Search runs through the real FTS index.
    let search = http(addr, "GET", "/search?q=phase3", &[], &[]).await;
    assert_eq!(search.status, 200);
    let search_html = search.text();
    assert!(search_html.contains("smoke.txt"), "{search_html}");
    assert!(search_html.contains("<mark>phase3</mark>"), "{search_html}");

    // Full download.
    let full = http(
        addr,
        "GET",
        &format!("/api/v1/items/{item_id}/download"),
        &[],
        &[],
    )
    .await;
    assert_eq!(full.status, 200, "{}", full.text());
    assert_eq!(full.body, payload);
    assert_eq!(full.header("accept-ranges"), Some("bytes"));
    let expected_length = payload.len().to_string();
    assert_eq!(
        full.header("content-length"),
        Some(expected_length.as_str())
    );
    let etag = full.header("etag").expect("etag").to_string();

    // Ranged download.
    let ranged = http(
        addr,
        "GET",
        &format!("/api/v1/items/{item_id}/download"),
        &[("range", "bytes=0-9".to_string())],
        &[],
    )
    .await;
    assert_eq!(ranged.status, 206, "{}", ranged.text());
    assert_eq!(ranged.body, b"hello phas");
    assert_eq!(ranged.header("content-range"), Some("bytes 0-9/17"));
    assert_eq!(ranged.header("content-length"), Some("10"));

    // Conditional request.
    let cached = http(
        addr,
        "GET",
        &format!("/api/v1/items/{item_id}/raw"),
        &[("if-none-match", etag.clone())],
        &[],
    )
    .await;
    assert_eq!(cached.status, 304);
    assert!(cached.body.is_empty());
    assert_eq!(cached.header("etag"), Some(etag.as_str()));

    // HEAD has the same metadata and no body.
    let head = http(
        addr,
        "HEAD",
        &format!("/api/v1/items/{item_id}/raw"),
        &[],
        &[],
    )
    .await;
    assert_eq!(head.status, 200);
    assert!(head.body.is_empty());
    assert_eq!(head.header("content-length"), Some("17"));

    // Upload page is wired and carries the API limits.
    let upload_page = http(addr, "GET", "/upload", &[], &[]).await;
    assert_eq!(upload_page.status, 200);
    let upload_html = upload_page.text();
    assert!(upload_html.contains("id=\"upload-form\""), "{upload_html}");
    assert!(upload_html.contains("/static/upload.js"), "{upload_html}");
    assert!(upload_html.contains("data-max-bytes="), "{upload_html}");

    // Unknown ids use the 404 page with chrome, never a 500.
    let missing = http(addr, "GET", "/items/does-not-exist", &[], &[]).await;
    assert_eq!(missing.status, 404);
    let missing_html = missing.text();
    assert!(missing_html.contains("Not found"), "{missing_html}");
    assert!(missing_html.contains("data-theme="), "{missing_html}");
    assert!(missing_html.contains("class=\"skip\" href=\"#main\""));

    shutdown.cancel();
    let _ = handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn server_side_upload_fallback_accepts_a_small_file() {
    let (addr, shutdown, handle, _dir) = boot().await;
    let boundary = "lw-boundary";
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"collection\"\r\n\r\n\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"tags\"\r\n\r\nyear:2026\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\nFallback file\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"fallback.txt\"\r\nContent-Type: text/plain\r\n\r\nfallback body\r\n\
         --{boundary}--\r\n"
    );
    let response = http(
        addr,
        "POST",
        "/upload",
        &[(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )],
        body.as_bytes(),
    )
    .await;
    assert_eq!(response.status, 303, "{}", response.text());
    let location = response.header("location").expect("location").to_string();
    assert!(location.starts_with("/items/"), "{location}");

    let page = http(addr, "GET", &location, &[], &[]).await;
    assert_eq!(page.status, 200);
    let html = page.text();
    assert!(html.contains("Fallback file"), "{html}");
    assert!(html.contains("fallback.txt"), "{html}");

    shutdown.cancel();
    let _ = handle.await;
}
