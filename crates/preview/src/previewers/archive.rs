//! Zip / tar / tar.gz entry trees without extraction.
//!
//! Zip is read from the central directory with `by_index_raw`, so no entry data
//! is decompressed. Tar (optionally gzip) is streamed and headers are skipped.
//!
//! Guards: entry count, total declared uncompressed size, compression ratio,
//! path depth and traversal. A ratio or total-size violation aborts the whole
//! render; traversal/deep names are skipped and reported in metadata.

use std::io::{BufReader, Read};
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use flate2::read::GzDecoder;
use serde::Serialize;
use serde_json::{Value, json};

use crate::config::{ArchiveLimits, PreviewConfig};
use crate::error::{PreviewError, Result};
use crate::input::StagedInput;
use crate::kind::Kind;
use crate::service::{DerivativeRecord, PreviewRequest, Previewer};

use super::util::{extension_in, mime_starts_with, new_record, write_text};

pub(crate) struct ArchivePreviewer {
    config: Arc<PreviewConfig>,
}

impl ArchivePreviewer {
    pub(crate) fn new(config: Arc<PreviewConfig>) -> Self {
        Self { config }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Zip,
    Tar,
    TarGz,
}

#[derive(Debug, Serialize)]
struct ArchiveEntry {
    path: String,
    size: u64,
    compressed_size: Option<u64>,
    depth: usize,
    is_dir: bool,
}

#[derive(Debug, Serialize)]
struct RejectedEntry {
    path: String,
    reason: &'static str,
}

#[derive(Debug)]
struct Tree {
    format: &'static str,
    entries: Vec<ArchiveEntry>,
    rejected: Vec<RejectedEntry>,
    total_uncompressed: u64,
    total_compressed: u64,
    truncated: bool,
}

#[async_trait]
impl Previewer for ArchivePreviewer {
    fn id(&self) -> &'static str {
        "archive"
    }

    fn supports(&self, req: &PreviewRequest<'_>) -> bool {
        // A WARC is gzip too, but not a tar. Claiming `.warc.gz` here makes the
        // tar parser fail and dead-letters `preview_render` for every crawl
        // WARC. Fall through to the WARC/fallback previewer instead.
        if req.filename.is_some_and(|name| {
            let lower = name.to_ascii_lowercase();
            lower.ends_with(".warc") || lower.ends_with(".warc.gz") || lower.ends_with(".warc.zst")
        }) {
            return false;
        }
        if req.media_kind == "archive"
            || mime_starts_with(req.mime, "application/zip")
            || matches!(
                req.mime,
                "application/x-tar" | "application/x-gzip" | "application/gzip"
            )
        {
            return true;
        }
        extension_in(req.filename, &["zip", "tar", "tar.gz", "tgz"])
            || req
                .filename
                .is_some_and(|name| name.to_ascii_lowercase().ends_with(".tar.gz"))
    }

    fn kinds(&self) -> &'static [Kind] {
        &[Kind::ArchiveTree]
    }

    async fn render(&self, input: StagedInput) -> Result<Vec<DerivativeRecord>> {
        let format = detect_format(&input)?;
        let path = input.path().to_path_buf();
        let work_dir = input.work_dir().to_path_buf();
        let limits = self.config.archive.clone();

        // Parsing and JSON tree assembly are CPU-bound; both stay off the
        // async executor.
        let (text, meta) = tokio::task::spawn_blocking(move || -> Result<(String, Value)> {
            let tree = parse(&path, format, &limits)?;
            let entry_count = tree.entries.len();
            let rejected_count = tree.rejected.len();
            let value = json!({
                "format": tree.format,
                "entries": tree.entries,
                "rejected": tree.rejected,
                "totals": {
                    "entries": entry_count,
                    "rejected": rejected_count,
                    "uncompressed": tree.total_uncompressed,
                    "compressed": tree.total_compressed,
                },
                "truncated": tree.truncated,
            });
            let text = serde_json::to_string_pretty(&value)?;
            let meta = json!({
                "previewer": "archive",
                "format": tree.format,
                "entry_count": entry_count,
                "rejected_count": rejected_count,
                "total_uncompressed": tree.total_uncompressed,
                "total_compressed": tree.total_compressed,
                "truncated": tree.truncated,
            });
            Ok((text, meta))
        })
        .await
        .map_err(|err| PreviewError::Internal(format!("archive worker panicked: {err}")))??;

        let out = write_text(&work_dir, "archive-tree.json", &text).await?;
        Ok(vec![new_record(
            Kind::ArchiveTree,
            out,
            "application/json",
            meta,
        )])
    }
}

fn detect_format(input: &StagedInput) -> Result<Format> {
    let name = input.filename().unwrap_or("").to_ascii_lowercase();
    if name.ends_with(".zip") || mime_starts_with(input.mime(), "application/zip") {
        return Ok(Format::Zip);
    }
    if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        return Ok(Format::TarGz);
    }
    if name.ends_with(".tar") || input.mime() == "application/x-tar" {
        return Ok(Format::Tar);
    }

    // Fall back to magic bytes.
    let mut magic = [0u8; 4];
    let mut file = std::fs::File::open(input.path())?;
    let read = file.read(&mut magic)?;
    if read >= 4 && magic == [0x50, 0x4b, 0x03, 0x04] {
        return Ok(Format::Zip);
    }
    if read >= 2 && magic[..2] == [0x1f, 0x8b] {
        return Ok(Format::TarGz);
    }
    // Tar magic lives at offset 257.
    Err(PreviewError::Unsupported(
        "not a zip or tar archive".to_string(),
    ))
}

fn parse(path: &Path, format: Format, limits: &ArchiveLimits) -> Result<Tree> {
    match format {
        Format::Zip => parse_zip(path, limits),
        Format::Tar => parse_tar(path, false, limits),
        Format::TarGz => parse_tar(path, true, limits),
    }
}

fn parse_zip(path: &Path, limits: &ArchiveLimits) -> Result<Tree> {
    let file = std::fs::File::open(path)?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|err| PreviewError::ArchiveInvalid(err.to_string()))?;
    let declared_entries = archive.len();
    if declared_entries > limits.max_entries {
        return Err(PreviewError::ArchiveBomb(format!(
            "archive declares {declared_entries} entries, limit is {}",
            limits.max_entries
        )));
    }

    let mut tree = Tree {
        format: "zip",
        entries: Vec::new(),
        rejected: Vec::new(),
        total_uncompressed: 0,
        total_compressed: 0,
        truncated: false,
    };

    for index in 0..declared_entries {
        let entry = archive
            .by_index_raw(index)
            .map_err(|err| PreviewError::ArchiveInvalid(err.to_string()))?;
        let name = entry
            .name()
            .map_err(|err| PreviewError::ArchiveInvalid(err.to_string()))?
            .into_owned();
        let size = entry.size();
        let compressed = entry.compressed_size();
        let is_dir = entry.is_dir();

        let Some(safe) = entry.enclosed_name() else {
            reject(&mut tree, &name, "path traversal or absolute path", limits);
            continue;
        };
        let depth = safe.components().count();
        if depth > limits.max_path_depth {
            reject(&mut tree, &name, "path depth exceeds limit", limits);
            continue;
        }

        if !is_dir && size > 0 {
            if compressed == 0 {
                return Err(PreviewError::ArchiveBomb(format!(
                    "entry {name:?} claims {size} uncompressed bytes with zero compressed bytes"
                )));
            }
            if size > compressed.saturating_mul(limits.max_ratio) {
                return Err(PreviewError::ArchiveBomb(format!(
                    "entry {name:?} compression ratio {}:1 exceeds the {}:1 limit",
                    size / compressed.max(1),
                    limits.max_ratio
                )));
            }
        }

        tree.total_uncompressed = tree.total_uncompressed.saturating_add(size);
        tree.total_compressed = tree.total_compressed.saturating_add(compressed);
        if tree.total_uncompressed > limits.max_total_uncompressed {
            return Err(PreviewError::ArchiveBomb(format!(
                "archive declares more than {} uncompressed bytes",
                limits.max_total_uncompressed
            )));
        }

        tree.entries.push(ArchiveEntry {
            path: name,
            size,
            compressed_size: Some(compressed),
            depth,
            is_dir,
        });
    }

    check_archive_ratio(&tree, limits)?;
    Ok(tree)
}

fn parse_tar(path: &Path, gzip: bool, limits: &ArchiveLimits) -> Result<Tree> {
    let file = std::fs::File::open(path)?;
    let compressed_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
    let header_allowance = (limits.max_entries as u64).saturating_mul(1024);
    let cap = limits
        .max_total_uncompressed
        .saturating_add(header_allowance)
        .saturating_add(1024 * 1024);

    let reader: Box<dyn Read> = if gzip {
        Box::new(GzDecoder::new(BufReader::new(file)))
    } else {
        Box::new(BufReader::new(file))
    };
    let capped = CappedReader::new(reader, cap);

    let mut tree = Tree {
        format: if gzip { "tar.gz" } else { "tar" },
        entries: Vec::new(),
        rejected: Vec::new(),
        total_uncompressed: 0,
        total_compressed: compressed_bytes,
        truncated: false,
    };

    let mut archive = tar::Archive::new(capped);
    let entries = archive
        .entries()
        .map_err(|err| PreviewError::ArchiveInvalid(err.to_string()))?;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                let message = err.to_string();
                if message.contains("archive exceeds") {
                    return Err(PreviewError::ArchiveBomb(message));
                }
                return Err(PreviewError::ArchiveInvalid(message));
            }
        };

        if tree.entries.len() + tree.rejected.len() >= limits.max_entries {
            return Err(PreviewError::ArchiveBomb(format!(
                "archive has more than {} entries",
                limits.max_entries
            )));
        }

        let raw_name = String::from_utf8_lossy(&entry.path_bytes()).to_string();
        let Some(depth) = safe_tar_path(&raw_name, limits.max_path_depth) else {
            reject(
                &mut tree,
                &raw_name,
                "path traversal, absolute or too deep",
                limits,
            );
            continue;
        };
        let size = entry.size();
        let is_dir = entry.header().entry_type().is_dir();
        if !is_dir
            && size > 0
            && compressed_bytes > 0
            && size > compressed_bytes.saturating_mul(limits.max_ratio)
        {
            return Err(PreviewError::ArchiveBomb(format!(
                "entry {raw_name:?} is too large for the compressed archive size"
            )));
        }
        tree.total_uncompressed = tree.total_uncompressed.saturating_add(size);
        if tree.total_uncompressed > limits.max_total_uncompressed {
            return Err(PreviewError::ArchiveBomb(format!(
                "archive declares more than {} uncompressed bytes",
                limits.max_total_uncompressed
            )));
        }
        tree.entries.push(ArchiveEntry {
            path: raw_name,
            size,
            compressed_size: None,
            depth,
            is_dir,
        });
    }

    check_archive_ratio(&tree, limits)?;
    Ok(tree)
}

fn check_archive_ratio(tree: &Tree, limits: &ArchiveLimits) -> Result<()> {
    if tree.total_compressed > 0
        && tree.total_uncompressed > tree.total_compressed.saturating_mul(limits.max_ratio)
    {
        return Err(PreviewError::ArchiveBomb(format!(
            "archive ratio {}:1 exceeds the {}:1 limit",
            tree.total_uncompressed / tree.total_compressed.max(1),
            limits.max_ratio
        )));
    }
    Ok(())
}

fn reject(tree: &mut Tree, path: &str, reason: &'static str, limits: &ArchiveLimits) {
    if tree.rejected.len() >= limits.max_reported_rejections {
        tree.truncated = true;
        return;
    }
    tree.rejected.push(RejectedEntry {
        path: path.chars().take(512).collect(),
        reason,
    });
}

/// Validate a tar entry name. Returns its depth (number of real components).
fn safe_tar_path(name: &str, max_depth: usize) -> Option<usize> {
    let name = name.trim_start_matches("./");
    if name.is_empty() || name.starts_with('/') || name.starts_with('\\') || name.contains('\0') {
        return None;
    }
    let mut depth = 0usize;
    for part in name.split(['/', '\\']) {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return None;
        }
        if part.len() >= 2 && part.as_bytes()[1] == b':' {
            return None;
        }
        depth += 1;
    }
    (depth > 0 && depth <= max_depth).then_some(depth)
}

struct CappedReader<R> {
    inner: R,
    remaining: u64,
}

impl<R> CappedReader<R> {
    fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            remaining: limit,
        }
    }
}

impl<R: Read> Read for CappedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 {
            return Err(std::io::Error::other("archive exceeds decompression limit"));
        }
        let max = buf.len().min(self.remaining as usize);
        let n = self.inner.read(&mut buf[..max])?;
        self.remaining = self.remaining.saturating_sub(n as u64);
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_zip(path: &Path, files: &[(&str, &[u8])]) {
        let file = std::fs::File::create(path).expect("create zip");
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, bytes) in files {
            writer.start_file(*name, options).expect("start file");
            writer.write_all(bytes).expect("write file");
        }
        writer.finish().expect("finish zip");
    }

    #[test]
    fn warc_gzip_is_not_claimed_as_a_tar() {
        let previewer = ArchivePreviewer::new(Arc::new(PreviewConfig::new("/tmp/derived")));
        let hash = "a".repeat(64);
        for name in ["run.warc", "run.warc.gz", "run.warc.zst"] {
            let req = PreviewRequest {
                blob_hash: &hash,
                mime: "application/gzip",
                media_kind: "archive",
                filename: Some(name),
                size: 10,
            };
            assert!(!previewer.supports(&req), "{name} is not a tar");
        }
        let req = PreviewRequest {
            blob_hash: &hash,
            mime: "application/gzip",
            media_kind: "archive",
            filename: Some("backup.tar.gz"),
            size: 10,
        };
        assert!(previewer.supports(&req));
    }

    #[test]
    fn zip_tree_lists_valid_entries_and_rejects_traversal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("fixture.zip");
        write_zip(
            &path,
            &[
                ("a.txt", b"alpha"),
                ("dir/b.txt", b"beta"),
                ("dir/nested/c.txt", b"gamma"),
                ("../evil.txt", b"nope"),
            ],
        );
        let tree = parse_zip(&path, &ArchiveLimits::default()).expect("parse");
        assert_eq!(tree.entries.len(), 3, "{:?}", tree.entries);
        assert_eq!(tree.rejected.len(), 1);
        assert!(tree.rejected[0].path.contains("evil"));
        assert_eq!(tree.total_uncompressed, 5 + 4 + 5);
    }

    #[test]
    fn zip_ratio_bomb_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("bomb.zip");
        let zeros = vec![0u8; 1024 * 1024];
        write_zip(&path, &[("zeros.bin", &zeros)]);
        let err = parse_zip(&path, &ArchiveLimits::default()).expect_err("must reject");
        assert!(matches!(err, PreviewError::ArchiveBomb(_)), "{err}");
    }

    #[test]
    fn zip_entry_count_limit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("many.zip");
        let files: Vec<(&str, &[u8])> = vec![("a", b"x"), ("b", b"x"), ("c", b"x")];
        write_zip(&path, &files);
        let limits = ArchiveLimits {
            max_entries: 2,
            ..ArchiveLimits::default()
        };
        let err = parse_zip(&path, &limits).expect_err("must reject");
        assert!(matches!(err, PreviewError::ArchiveBomb(_)));
    }

    #[test]
    fn tar_gz_tree_is_listed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("fixture.tar.gz");
        {
            let file = std::fs::File::create(&path).expect("create");
            let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
            let mut builder = tar::Builder::new(encoder);
            for (name, bytes) in [
                ("one.txt", b"one".as_slice()),
                ("two.txt", b"two".as_slice()),
                ("sub/three.txt", b"three".as_slice()),
            ] {
                let mut header = tar::Header::new_gnu();
                header.set_size(bytes.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder
                    .append_data(&mut header, name, bytes)
                    .expect("append");
            }
            builder.finish().expect("finish tar");
        }
        let tree = parse_tar(&path, true, &ArchiveLimits::default()).expect("parse");
        assert_eq!(tree.entries.len(), 3);
        assert_eq!(tree.format, "tar.gz");
    }

    #[test]
    fn tar_traversal_is_skipped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("evil.tar");
        // The tar crate refuses to write `..` names, so build the 512-byte
        // header by hand to exercise the parser's own guard.
        let mut header = [0u8; 512];
        header[..12].copy_from_slice(b"../evil.txt\0");
        write_octal(&mut header[100..108], 0o644);
        write_octal(&mut header[108..116], 0);
        write_octal(&mut header[116..124], 0);
        write_octal(&mut header[124..136], 3);
        write_octal(&mut header[136..148], 0);
        header[148..156].fill(b' ');
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let checksum: u64 = header.iter().map(|byte| u64::from(*byte)).sum();
        let checksum_field = format!("{checksum:06o}\0 ");
        header[148..156].copy_from_slice(checksum_field.as_bytes());

        let mut bytes = header.to_vec();
        bytes.extend_from_slice(b"bad");
        bytes.resize(1024, 0);
        bytes.extend_from_slice(&[0u8; 1024]);
        std::fs::write(&path, bytes).expect("write tar");

        let tree = parse_tar(&path, false, &ArchiveLimits::default()).expect("parse");
        assert!(tree.entries.is_empty());
        assert_eq!(tree.rejected.len(), 1);
    }

    fn write_octal(field: &mut [u8], value: u64) {
        field.fill(b'0');
        let text = format!("{value:o}");
        let start = field.len() - 1 - text.len();
        field[start..start + text.len()].copy_from_slice(text.as_bytes());
        field[field.len() - 1] = 0;
    }
}
