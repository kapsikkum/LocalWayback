//! Phase 4: preview engine wired into ingest, HTTP and the reader UI.

use std::collections::HashMap;
use std::io::{Cursor, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use localwayback_app::AppState;
use localwayback_app::jobs::{PreviewPurger, register_preview_jobs};
use localwayback_app::preview::build_preview_service;
use localwayback_core::jobs::runner::execute_job;
use localwayback_core::jobs::{JobRegistry, JobRunner, RunnerConfig};
use localwayback_ingest::IngestService;
use localwayback_ingest::jobs::register_ingest_jobs;
use localwayback_preview::{Kind, PreviewService};
use localwayback_server::{ServeSettings, build_app};
use localwayback_storage::jobs::{BlobGcHandler, register_storage_jobs};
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
    let status = lines
        .next()
        .unwrap_or_default()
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

struct Boot {
    addr: std::net::SocketAddr,
    shutdown: CancellationToken,
    runner: Option<(CancellationToken, tokio::task::JoinHandle<()>)>,
    previews: Arc<PreviewService>,
    derived: std::path::PathBuf,
    pool: sqlx::AnyPool,
    queue: Arc<localwayback_core::jobs::JobQueue>,
    registry: Arc<JobRegistry>,
    _dir: tempfile::TempDir,
}

async fn boot(with_runner: bool) -> Boot {
    let env = test_env_with(
        &["hot"],
        localwayback_core::domain::PlacementMode::HotThenReplicate,
        |_| {},
    )
    .await;
    let ingest = IngestService::new(
        env.pool.clone(),
        env.router.clone(),
        &env.config.storage.data_dir,
        env.config.uploads.clone(),
    )
    .expect("ingest");
    let previews = build_preview_service(&env.config.preview, &env.config.storage.data_dir)
        .expect("preview config")
        .expect("previews enabled");
    let derived = previews.config().derived_dir.clone();

    let mut registry = JobRegistry::new();
    register_storage_jobs(&mut registry, env.router.clone());
    registry.insert(BlobGcHandler::with_purger(
        env.router.clone(),
        PreviewPurger::new(previews.clone()),
    ));
    register_ingest_jobs(&mut registry, ingest.clone());
    register_preview_jobs(
        &mut registry,
        previews.clone(),
        env.pool.clone(),
        env.router.clone(),
    );

    let registry = Arc::new(registry);
    let runner = if with_runner {
        let mut per_kind = HashMap::new();
        per_kind.insert("preview_render".to_string(), 1usize);
        let runner = Arc::new(JobRunner::new(
            env.queue.clone(),
            registry.clone(),
            RunnerConfig {
                global_concurrency: 4,
                tick: Duration::from_millis(25),
                per_kind,
            },
        ));
        let token = runner.shutdown_token();
        let handle = tokio::spawn(async move {
            let _ = runner.run().await;
        });
        Some((token, handle))
    } else {
        None
    };
    let state = AppState::new(
        env.pool.clone(),
        env.router.clone(),
        ingest,
        Arc::new(env.config.clone()),
        env.config.storage.data_dir.clone(),
        false,
        Some(env.queue.clone()),
        Some(previews.clone()),
    );
    let app = build_app(state, &ServeSettings::from_config(&env.config.server));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let shutdown = CancellationToken::new();
    let token = shutdown.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move { token.cancelled().await })
            .await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    Boot {
        addr,
        shutdown,
        runner,
        previews,
        derived,
        pool: env.pool,
        queue: env.queue,
        registry,
        _dir: env.dir,
    }
}

async fn upload(addr: std::net::SocketAddr, filename: &str, mime: &str, bytes: &[u8]) -> String {
    let create = http(
        addr,
        "POST",
        "/api/v1/uploads",
        &[("content-type", "application/json".to_string())],
        format!(
            "{{\"filename\":{filename:?},\"size_hint\":{},\"claimed_mime\":{mime:?}}}",
            bytes.len()
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(create.status, 201, "{}", create.text());
    let upload: Value = serde_json::from_slice(&create.body).expect("json");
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
    serde_json::from_slice::<Value>(&complete.body).expect("json")["item_id"]
        .as_str()
        .expect("item id")
        .to_string()
}

async fn poll_preview(addr: std::net::SocketAddr, item_id: &str, kind: &str) -> HttpResponse {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let response = http(
            addr,
            "GET",
            &format!("/api/v1/items/{item_id}/preview/{kind}"),
            &[],
            &[],
        )
        .await;
        if response.status == 200 {
            return response;
        }
        assert_eq!(response.status, 202, "{}", response.text());
        assert!(
            Instant::now() < deadline,
            "preview {kind} did not render: {}",
            response.text()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn poll_page(addr: std::net::SocketAddr, item_id: &str, needle: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let page = http(addr, "GET", &format!("/items/{item_id}"), &[], &[]).await;
        assert_eq!(page.status, 200);
        let html = page.text();
        if html.contains(needle) {
            return html;
        }
        assert!(
            Instant::now() < deadline,
            "item page never contained {needle:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn png_4000x3000() -> Vec<u8> {
    let image = image::RgbaImage::from_fn(4000, 3000, |x, y| {
        if ((x / 64) + (y / 64)) % 2 == 0 {
            image::Rgba([220, 210, 190, 255])
        } else {
            image::Rgba([40, 40, 48, 255])
        }
    });
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgba8(image)
        .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
        .expect("encode png");
    bytes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn image_preview_renders_after_upload_and_serves_etag() {
    let boot = boot(true).await;
    let item_id = upload(boot.addr, "checker.png", "image/png", &png_4000x3000()).await;

    let preview = poll_preview(boot.addr, &item_id, "thumb1024").await;
    assert_eq!(
        preview.header("content-type"),
        Some("image/png"),
        "{}",
        preview.text()
    );
    assert!(preview.body.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_eq!(
        preview.header("cache-control"),
        Some("public, max-age=86400")
    );
    let etag = preview.header("etag").expect("etag").to_string();

    let cached = http(
        boot.addr,
        "GET",
        &format!("/api/v1/items/{item_id}/preview/thumb1024"),
        &[("if-none-match", etag.clone())],
        &[],
    )
    .await;
    assert_eq!(cached.status, 304);
    assert_eq!(cached.header("etag"), Some(etag.as_str()));

    let page = poll_page(boot.addr, &item_id, "/preview/thumb1024").await;
    assert!(page.contains("srcset="), "{page}");
    assert!(page.contains("/preview/thumb256"), "{page}");

    stop(boot).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn text_preview_is_sanitised_and_csp_guarded() {
    let boot = boot(true).await;
    let payload = b"<script>alert(1)</script>\nhello archive\n";
    let item_id = upload(boot.addr, "evil.txt", "text/plain", payload).await;

    let preview = poll_preview(boot.addr, &item_id, "text").await;
    assert_eq!(preview.header("content-type"), Some("text/html"));
    assert_eq!(preview.header("x-content-type-options"), Some("nosniff"));
    let csp = preview.header("content-security-policy").expect("csp");
    assert!(csp.contains("default-src 'none'"), "{csp}");
    assert!(csp.contains("script-src 'none'"), "{csp}");
    let html = preview.text();
    assert!(!html.contains("<script>alert"), "{html}");
    assert!(
        html.contains("&#60;script&#62;") || html.contains("&lt;script&gt;"),
        "{html}"
    );

    let page = poll_page(boot.addr, &item_id, "/preview/text").await;
    assert!(page.contains("Sanitised text preview"), "{page}");

    stop(boot).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn zip_item_page_lists_entries_from_meta() {
    let boot = boot(true).await;
    let mut bytes = Vec::new();
    {
        let mut zip = zip::ZipWriter::new(Cursor::new(&mut bytes));
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("readme.txt", options).expect("zip entry");
        zip.write_all(b"read me\n").expect("zip write");
        zip.start_file("src/main.rs", options).expect("zip entry");
        zip.write_all(b"fn main() {}\n").expect("zip write");
        zip.finish().expect("zip finish");
    }
    let item_id = upload(boot.addr, "bundle.zip", "application/zip", &bytes).await;

    let page = poll_page(boot.addr, &item_id, "readme.txt").await;
    assert!(page.contains("Archive contents"), "{page}");
    assert!(page.contains("src/main.rs"), "{page}");

    stop(boot).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_preview_returns_202_and_the_job_fills_it() {
    let boot = boot(false).await;
    let item_id = upload(boot.addr, "queued.txt", "text/plain", b"queued preview\n").await;

    let started = Instant::now();
    let page = http(boot.addr, "GET", &format!("/items/{item_id}"), &[], &[]).await;
    assert_eq!(page.status, 200);
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "item page without a preview took {:?}",
        started.elapsed()
    );

    let pending = http(
        boot.addr,
        "GET",
        &format!("/api/v1/items/{item_id}/preview/text"),
        &[],
        &[],
    )
    .await;
    assert_eq!(pending.status, 202, "{}", pending.text());
    let body: Value = serde_json::from_slice(&pending.body).expect("json");
    assert_eq!(body["status"], "pending");

    let pending_jobs: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM jobs WHERE kind = 'preview_render' AND status IN ('queued', 'running')",
    )
    .fetch_one(&boot.pool)
    .await
    .expect("count jobs");
    assert!(pending_jobs >= 1, "no preview job enqueued");

    let handler = boot.registry.get("preview_render").expect("handler");
    let job = boot
        .queue
        .claim("preview_render", 1)
        .await
        .expect("claim")
        .expect("job");
    execute_job(boot.queue.clone(), handler, job, CancellationToken::new()).await;

    let rendered = http(
        boot.addr,
        "GET",
        &format!("/api/v1/items/{item_id}/preview/text"),
        &[],
        &[],
    )
    .await;
    assert_eq!(rendered.status, 200, "{}", rendered.text());

    stop(boot).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blob_gc_purges_derivative_files() {
    let boot = boot(false).await;
    let mut bytes = Vec::new();
    {
        let image = image::RgbaImage::from_fn(512, 512, |x, y| {
            image::Rgba([(x % 255) as u8, (y % 255) as u8, 120, 255])
        });
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
            .expect("encode png");
    }
    let item_id = upload(boot.addr, "gc.png", "image/png", &bytes).await;

    let blob_hash: String =
        localwayback_core::db::query_scalar("SELECT primary_blob_hash FROM items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(&boot.pool)
            .await
            .expect("blob hash");
    let handler = boot.registry.get("preview_render").expect("handler");
    let job = boot
        .queue
        .claim("preview_render", 1)
        .await
        .expect("claim")
        .expect("job");
    execute_job(boot.queue.clone(), handler, job, CancellationToken::new()).await;
    assert!(
        boot.previews
            .cached(&blob_hash, Kind::ImageThumb256)
            .await
            .expect("cache")
            .is_some()
    );
    assert!(
        boot.derived
            .join("image_thumb_256")
            .join(&blob_hash)
            .exists()
    );

    localwayback_core::db::query("DELETE FROM item_collections WHERE item_id = ?")
        .bind(&item_id)
        .execute(&boot.pool)
        .await
        .expect("unlink collections");
    localwayback_core::db::query("DELETE FROM item_tags WHERE item_id = ?")
        .bind(&item_id)
        .execute(&boot.pool)
        .await
        .expect("unlink tags");
    localwayback_core::db::query("DELETE FROM items WHERE id = ?")
        .bind(&item_id)
        .execute(&boot.pool)
        .await
        .expect("delete item");
    localwayback_core::db::query("DELETE FROM blob_replicas WHERE blob_hash = ?")
        .bind(&blob_hash)
        .execute(&boot.pool)
        .await
        .expect("delete replicas");

    boot.queue
        .enqueue("blob_gc", &serde_json::json!({"trash_limit": 1000}), 10)
        .await
        .expect("enqueue gc");
    let gc = boot.registry.get("blob_gc").expect("gc handler");
    let job = boot
        .queue
        .claim("blob_gc", 1)
        .await
        .expect("claim")
        .expect("gc job");
    execute_job(boot.queue.clone(), gc, job, CancellationToken::new()).await;

    assert!(
        boot.previews
            .cached(&blob_hash, Kind::ImageThumb256)
            .await
            .expect("cache")
            .is_none()
    );
    assert!(
        !boot
            .derived
            .join("image_thumb_256")
            .join(&blob_hash)
            .exists()
    );

    let missing = http(
        boot.addr,
        "GET",
        &format!("/api/v1/items/{item_id}/preview/thumb256"),
        &[],
        &[],
    )
    .await;
    assert_eq!(missing.status, 404);

    stop(boot).await;
}

async fn stop(boot: Boot) {
    boot.shutdown.cancel();
    if let Some((token, handle)) = boot.runner {
        token.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }
}
