//! End-to-end tests for the preview engine. External tools are optional:
//! tests that need them skip themselves when the tool is absent.

use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

use localwayback_preview::{
    BlobReader, Kind, PreviewConfig, PreviewError, PreviewRequest, PreviewService, ToolPaths,
};

fn blob_hash(seed: u8) -> String {
    format!("{seed:02x}").repeat(32)
}

fn config(root: &Path, cache_bytes: u64) -> PreviewConfig {
    let mut config = PreviewConfig::new(root.join("derived"));
    config.cache_bytes = cache_bytes;
    config.tools = ToolPaths::discover();
    config.concurrency = 2;
    // Debug builds are much slower at image resizing and syntax highlighting
    // than production builds; the engine defaults stay at 10 s.
    config.timeouts.render = Duration::from_secs(120);
    config
}

async fn service(root: &Path) -> PreviewService {
    PreviewService::new(config(root, 256 * 1024 * 1024)).expect("service")
}

async fn render_file(
    service: &PreviewService,
    path: &Path,
    mime: &str,
    kind: &str,
    filename: Option<&str>,
    hash: &str,
) -> Result<Vec<localwayback_preview::DerivativeRecord>, PreviewError> {
    let size = std::fs::metadata(path).expect("metadata").len();
    let reader = BlobReader::from_file(path).await.expect("reader");
    service
        .render(
            &PreviewRequest {
                blob_hash: hash,
                mime,
                media_kind: kind,
                filename,
                size,
            },
            reader,
        )
        .await
}

fn checkerboard(path: &Path, width: u32, height: u32) {
    let image = image::RgbImage::from_fn(width, height, |x, y| {
        if ((x / 8) + (y / 8)) % 2 == 0 {
            image::Rgb([20, 40, 60])
        } else {
            image::Rgb([220, 230, 240])
        }
    });
    image::DynamicImage::ImageRgb8(image)
        .save_with_format(path, image::ImageFormat::Jpeg)
        .expect("write jpeg");
}

fn text_fixture(path: &Path) {
    let mut text = String::new();
    text.push_str("<!doctype html><html><body><script>alert('boom')</script>\n");
    let line = "fn main() { println!(\"<script>alert(1)</script>\"); } // filler filler filler\n";
    while text.len() < 1024 * 1024 + 512 {
        text.push_str(line);
    }
    std::fs::write(path, text).expect("write text");
}

fn python_like_fixture(path: &Path) {
    let mut text = String::new();
    let line = "def handler(event):\n    return \"<script>alert(1)</script>\"\n\n";
    while text.len() < 1024 * 1024 + 512 {
        text.push_str(line);
    }
    std::fs::write(path, text).expect("write python fixture");
}

fn rust_like_fixture(path: &Path) {
    let mut text = String::new();
    let line = "fn main() { println!(\"<script>alert(1)</script>\"); }\n";
    while text.len() < 4096 {
        text.push_str(line);
    }
    std::fs::write(path, text).expect("write rust fixture");
}

fn zip_fixture(path: &Path, files: &[(&str, &[u8])]) {
    let file = std::fs::File::create(path).expect("zip");
    let mut writer = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, bytes) in files {
        writer.start_file(*name, options).expect("start");
        writer.write_all(bytes).expect("write");
    }
    writer.finish().expect("finish");
}

fn tar_gz_fixture(path: &Path) {
    let file = std::fs::File::create(path).expect("tar");
    let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
    let mut builder = tar::Builder::new(encoder);
    for (name, bytes) in [
        ("one.txt", b"one".as_slice()),
        ("two.txt", b"two".as_slice()),
        ("nested/three.txt", b"three".as_slice()),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, name, bytes)
            .expect("append");
    }
    builder.finish().expect("finish");
}

/// Assemble a minimal one-page PDF with a correct xref table.
fn pdf_fixture(path: &Path) {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Contents 4 0 R \
         /Resources << /Font << /F1 5 0 R >> >> >>"
            .to_string(),
        "<< /Length 44 >>\nstream\nBT /F1 24 Tf 40 100 Td (Hello LocalWayback) Tj ET\nendstream"
            .to_string(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ];

    let mut body = String::from("%PDF-1.4\n");
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(body.len());
        body.push_str(&format!("{} 0 obj\n{}\nendobj\n", index + 1, object));
    }
    let xref = body.len();
    body.push_str(&format!("xref\n0 {}\n", objects.len() + 1));
    body.push_str("0000000000 65535 f \n");
    for offset in &offsets {
        body.push_str(&format!("{offset:010} 00000 n \n"));
    }
    body.push_str(&format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
        objects.len() + 1,
        xref
    ));
    std::fs::write(path, body).expect("write pdf");
}

#[tokio::test]
async fn image_renders_two_thumbnails_and_handles_cache() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("checker.jpg");
    checkerboard(&path, 4000, 3000);

    let service = service(dir.path()).await;
    let hash = blob_hash(0x11);
    let records = render_file(
        &service,
        &path,
        "image/jpeg",
        "image",
        Some("checker.jpg"),
        &hash,
    )
    .await
    .expect("render");
    assert_eq!(records.len(), 2);

    let thumb256 = records
        .iter()
        .find(|record| record.kind == Kind::ImageThumb256)
        .expect("256");
    let thumb1024 = records
        .iter()
        .find(|record| record.kind == Kind::ImageThumb1024)
        .expect("1024");
    assert_eq!((thumb256.width, thumb256.height), (Some(256), Some(192)));
    assert_eq!((thumb1024.width, thumb1024.height), (Some(1024), Some(768)));
    assert!(thumb256.path.starts_with(dir.path().join("derived")));

    // Cache hit: same path, same inode/mtime, no rewrite.
    let first = std::fs::metadata(&thumb256.path).expect("stat");
    tokio::time::sleep(Duration::from_millis(30)).await;
    let cached = service
        .cached(&hash, Kind::ImageThumb256)
        .await
        .expect("cached")
        .expect("entry");
    assert_eq!(cached.path, thumb256.path);
    let second = std::fs::metadata(&cached.path).expect("stat");
    assert_eq!(first.ino(), second.ino());
    assert_eq!(first.modified().ok(), second.modified().ok());

    let again = render_file(
        &service,
        &path,
        "image/jpeg",
        "image",
        Some("checker.jpg"),
        &hash,
    )
    .await
    .expect("cached render");
    assert_eq!(again[0].path, records[0].path);

    // Determinism: purge and re-encode, bytes must be identical.
    let before = std::fs::read(&thumb256.path).expect("read");
    service.purge_blob(&hash).await.expect("purge");
    assert!(!thumb256.path.exists());
    let rerendered = render_file(
        &service,
        &path,
        "image/jpeg",
        "image",
        Some("checker.jpg"),
        &hash,
    )
    .await
    .expect("rerender");
    let thumb = rerendered
        .iter()
        .find(|record| record.kind == Kind::ImageThumb256)
        .expect("256 again");
    let after = std::fs::read(&thumb.path).expect("read again");
    assert_eq!(before, after, "image encoding must be deterministic");
}

#[tokio::test]
async fn text_is_escaped_and_truncated() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("sample.rs");
    text_fixture(&path);

    let service = service(dir.path()).await;
    let hash = blob_hash(0x22);
    let records = render_file(
        &service,
        &path,
        "text/plain",
        "code",
        Some("sample.rs"),
        &hash,
    )
    .await
    .expect("render");
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.kind, Kind::TextHighlight);
    let html = std::fs::read_to_string(&record.path).expect("read html");
    assert!(html.contains("&lt;script&gt;"), "input must be escaped");
    assert!(!html.contains("<script>"), "raw script must never appear");
    assert!(!html.contains("alert(1)</script>"));
    let highlighted = record.meta["highlighted"].as_bool().unwrap_or(false);
    let capped = record.meta["highlight_capped"].as_bool().unwrap_or(false);
    assert!(
        !highlighted || capped,
        "large files may only be highlighted up to the cap"
    );
    if highlighted {
        assert!(
            html.contains("<span"),
            "highlighted output should use spans"
        );
    }
    assert!(
        record.meta["truncated"].as_bool().unwrap_or(false),
        "1 MiB cap must be reported"
    );
    let text = record.text.as_deref().expect("text");
    assert!(text.contains("<script>alert(1)</script>"));
    assert!(text.len() <= 1024 * 1024);
}

#[tokio::test]
async fn large_python_text_respects_highlight_budget() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("large.py");
    python_like_fixture(&path);

    let service = service(dir.path()).await;
    let started = Instant::now();
    let records = render_file(
        &service,
        &path,
        "text/plain",
        "code",
        Some("large.py"),
        &blob_hash(0x23),
    )
    .await
    .expect("render");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(15),
        "1 MiB debug render took {elapsed:?} (budget guard, not a benchmark)"
    );

    let record = &records[0];
    assert_eq!(record.kind, Kind::TextHighlight);
    let html = std::fs::read_to_string(&record.path).expect("read html");
    assert!(html.contains("&lt;script&gt;"), "input must be escaped");
    assert!(!html.contains("<script>"), "raw script must never appear");

    let highlighted = record.meta["highlighted"].as_bool().unwrap_or(false);
    let capped = record.meta["highlight_capped"].as_bool().unwrap_or(false);
    assert!(
        !highlighted || capped,
        "meta must report the highlight cap or a plain fallback: {elapsed:?}"
    );
    if highlighted {
        assert!(record.meta["highlight_bytes"].as_u64().unwrap_or(u64::MAX) <= 256 * 1024);
    }
    eprintln!(
        "large_python_text render: {elapsed:?}, meta={}",
        record.meta
    );
}

#[tokio::test]
async fn small_rust_file_highlights_deterministically() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("small.rs");
    rust_like_fixture(&path);
    assert!(std::fs::metadata(&path).expect("stat").len() >= 4096);

    let service = service(dir.path()).await;
    let hash = blob_hash(0x24);
    let records = render_file(
        &service,
        &path,
        "text/plain",
        "code",
        Some("small.rs"),
        &hash,
    )
    .await
    .expect("render");
    let record = &records[0];
    assert_eq!(record.meta["highlighted"], serde_json::json!(true));
    let html = std::fs::read_to_string(&record.path).expect("read html");
    assert!(html.contains("<span"));
    assert!(html.contains("&lt;script&gt;"));
    assert!(!html.contains("<script>"));
    let before = std::fs::read(&record.path).expect("read bytes");

    service.purge_blob(&hash).await.expect("purge");
    let rerendered = render_file(
        &service,
        &path,
        "text/plain",
        "code",
        Some("small.rs"),
        &hash,
    )
    .await
    .expect("rerender");
    let after = std::fs::read(&rerendered[0].path).expect("read again");
    assert_eq!(before, after, "highlight output must be deterministic");
}

#[tokio::test]
async fn archives_list_entries_and_enforce_guards() {
    let dir = tempfile::tempdir().expect("tempdir");
    let service = service(dir.path()).await;

    let zip_path = dir.path().join("fixture.zip");
    zip_fixture(
        &zip_path,
        &[
            ("a.txt", b"alpha"),
            ("dir/b.txt", b"beta"),
            ("dir/nested/c.txt", b"gamma"),
            ("../evil.txt", b"nope"),
        ],
    );
    let records = render_file(
        &service,
        &zip_path,
        "application/zip",
        "archive",
        Some("fixture.zip"),
        &blob_hash(0x33),
    )
    .await
    .expect("zip render");
    let tree: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&records[0].path).expect("read"))
            .expect("json");
    assert_eq!(tree["entries"].as_array().expect("entries").len(), 3);
    assert_eq!(tree["rejected"].as_array().expect("rejected").len(), 1);

    let tgz_path = dir.path().join("fixture.tar.gz");
    tar_gz_fixture(&tgz_path);
    let records = render_file(
        &service,
        &tgz_path,
        "application/gzip",
        "archive",
        Some("fixture.tar.gz"),
        &blob_hash(0x34),
    )
    .await
    .expect("tar.gz render");
    let tree: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&records[0].path).expect("read"))
            .expect("json");
    assert_eq!(tree["entries"].as_array().expect("entries").len(), 3);

    // A deliberately high-ratio entry must be rejected as a bomb.
    let bomb_path = dir.path().join("bomb.zip");
    let zeros = vec![0u8; 1024 * 1024];
    zip_fixture(&bomb_path, &[("zeros.bin", &zeros)]);
    let err = render_file(
        &service,
        &bomb_path,
        "application/zip",
        "archive",
        Some("bomb.zip"),
        &blob_hash(0x35),
    )
    .await
    .expect_err("bomb must fail");
    assert!(matches!(err, PreviewError::ArchiveBomb(_)), "{err}");
}

#[tokio::test]
async fn pdf_uses_poppler_when_present_or_falls_back() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("page.pdf");
    pdf_fixture(&path);
    let service = service(dir.path()).await;
    let hash = blob_hash(0x44);
    let records = render_file(
        &service,
        &path,
        "application/pdf",
        "document",
        Some("page.pdf"),
        &hash,
    )
    .await
    .expect("render");

    let tools = ToolPaths::discover();
    if tools.pdftotext.is_none() && tools.pdftoppm.is_none() {
        assert_eq!(records[0].kind, Kind::FallbackPeek);
        assert!(records[0].text.as_deref().unwrap_or("").contains("size:"));
        return;
    }
    if tools.pdftotext.is_some() {
        let text = records
            .iter()
            .find(|record| record.kind == Kind::PdfText)
            .expect("pdf text");
        assert!(text.text.as_deref().unwrap_or("").contains("Hello"));
    }
    if tools.pdftoppm.is_some() {
        // Determinism check for the rasterised page.
        let page = records
            .iter()
            .find(|record| record.kind == Kind::PdfPage1)
            .expect("page");
        let before = std::fs::read(&page.path).expect("read page");
        service.purge_blob(&hash).await.expect("purge");
        let again = render_file(
            &service,
            &path,
            "application/pdf",
            "document",
            Some("page.pdf"),
            &hash,
        )
        .await
        .expect("rerender");
        let page = again
            .iter()
            .find(|record| record.kind == Kind::PdfPage1)
            .expect("page again");
        assert_eq!(before, std::fs::read(&page.path).expect("read again"));
    }
}

#[tokio::test]
async fn cache_lru_evicts_the_oldest_entry() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut cfg = config(dir.path(), 30 * 1024);
    cfg.tools = ToolPaths::default();
    let service = PreviewService::new(cfg).expect("service");

    let first = dir.path().join("first.bin");
    let second = dir.path().join("second.bin");
    std::fs::write(&first, vec![0xABu8; 8192]).expect("write");
    std::fs::write(&second, vec![0xCDu8; 8192]).expect("write");

    let hash_a = blob_hash(0x55);
    let hash_b = blob_hash(0x66);
    let a = render_file(
        &service,
        &first,
        "application/octet-stream",
        "other",
        None,
        &hash_a,
    )
    .await
    .expect("render a");
    let a_path = a[0].path.clone();
    assert!(a_path.exists());
    let b = render_file(
        &service,
        &second,
        "application/octet-stream",
        "other",
        None,
        &hash_b,
    )
    .await
    .expect("render b");
    assert!(b[0].path.exists());
    assert!(
        service
            .cached(&hash_a, Kind::FallbackPeek)
            .await
            .expect("cached a")
            .is_none(),
        "oldest entry must be evicted"
    );
    assert!(!a_path.exists());
    assert!(
        service
            .cached(&hash_b, Kind::FallbackPeek)
            .await
            .expect("cached b")
            .is_some()
    );
}

#[tokio::test]
async fn invalid_hash_and_paths_are_rejected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let service = service(dir.path()).await;
    let path = dir.path().join("file.txt");
    std::fs::write(&path, b"hello").expect("write");

    let err = render_file(
        &service,
        &path,
        "text/plain",
        "text",
        Some("file.txt"),
        "../escape",
    )
    .await
    .expect_err("bad hash");
    assert!(matches!(err, PreviewError::InvalidHash(_)), "{err}");

    let err = service
        .cached("not-a-hash", Kind::TextHighlight)
        .await
        .expect_err("bad cached hash");
    assert!(matches!(err, PreviewError::InvalidHash(_)));

    let records = render_file(
        &service,
        &path,
        "text/plain",
        "text",
        Some("file.txt"),
        &blob_hash(0x77),
    )
    .await
    .expect("render");
    let derived = std::fs::canonicalize(dir.path().join("derived")).expect("derived");
    for record in &records {
        assert!(
            record.path.starts_with(&derived),
            "{} escaped the cache",
            record.path.display()
        );
    }
}

#[tokio::test]
async fn epub_extracts_chapter_text() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("book.epub");
    let container = r#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;
    let opf = r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf">
  <manifest><item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/></manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#;
    let chapter = "<html><head><title>Chapter One</title></head><body><h1>Chapter One</h1><p>Hello epub.</p></body></html>";
    zip_fixture(
        &path,
        &[
            ("mimetype", b"application/epub+zip"),
            ("META-INF/container.xml", container.as_bytes()),
            ("OEBPS/content.opf", opf.as_bytes()),
            ("OEBPS/ch1.xhtml", chapter.as_bytes()),
        ],
    );

    let service = service(dir.path()).await;
    let records = render_file(
        &service,
        &path,
        "application/epub+zip",
        "document",
        Some("book.epub"),
        &blob_hash(0x88),
    )
    .await
    .expect("epub render");
    assert_eq!(records[0].kind, Kind::EpubContent);
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&records[0].path).expect("read"))
            .expect("json");
    assert_eq!(json["chapter_count"], 1);
    assert!(
        json["chapters"][0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("Hello epub.")
    );
}

#[tokio::test]
async fn audio_waveform_when_ffmpeg_is_present() {
    let Some(ffmpeg) = ToolPaths::discover().ffmpeg else {
        eprintln!("skipping: ffmpeg not found");
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("tone.wav");
    // 1 second, 8 kHz, mono, 16-bit PCM.
    let samples = 8000u32;
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + samples * 2).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&8000u32.to_le_bytes());
    wav.extend_from_slice(&16000u32.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(samples * 2).to_le_bytes());
    for i in 0..samples {
        let value =
            ((i as f32 * 440.0 * 2.0 * std::f32::consts::PI / 8000.0).sin() * 10000.0) as i16;
        wav.extend_from_slice(&value.to_le_bytes());
    }
    std::fs::write(&path, &wav).expect("write wav");

    let mut cfg = config(dir.path(), 256 * 1024 * 1024);
    cfg.tools.ffmpeg = Some(ffmpeg);
    let service = PreviewService::new(cfg).expect("service");
    let records = render_file(
        &service,
        &path,
        "audio/wav",
        "audio",
        Some("tone.wav"),
        &blob_hash(0x99),
    )
    .await
    .expect("audio render");
    assert_eq!(records[0].kind, Kind::AudioWaveform);
    assert_eq!(records[0].width, Some(800));
    assert_eq!(records[0].height, Some(120));
}

#[tokio::test]
async fn sleeping_sidecar_is_timed_out() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let script = dir.path().join("fake-ffmpeg.sh");
    std::fs::write(&script, "#!/bin/sh\nsleep 10\n").expect("write script");
    let mut perms = std::fs::metadata(&script).expect("stat").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).expect("chmod");

    let mut cfg = config(dir.path(), 1024 * 1024);
    cfg.tools.ffmpeg = Some(script);
    cfg.timeouts.render = Duration::from_millis(200);
    cfg.timeouts.video_poster = Duration::from_millis(200);
    let service = PreviewService::new(cfg).expect("service");

    let path = dir.path().join("clip.mp4");
    std::fs::write(&path, vec![0u8; 4096]).expect("write");
    let started = tokio::time::Instant::now();
    let err = render_file(
        &service,
        &path,
        "video/mp4",
        "video",
        Some("clip.mp4"),
        &blob_hash(0xAA),
    )
    .await
    .expect_err("must time out");
    assert!(
        matches!(
            err,
            PreviewError::Timeout { .. } | PreviewError::ToolFailed { .. }
        ),
        "{err}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "sidecar was not killed promptly"
    );
}
