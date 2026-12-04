//! File type detection: magic bytes first, filename extension second.
//!
//! The client-declared MIME is stored as `mime_claimed` and never trusted for
//! rendering decisions.

use localwayback_core::domain::MediaKind;
use serde::Serialize;

use crate::error::IngestError;

pub const SNIFF_BYTES: usize = 8192;

#[derive(Debug, Clone, Serialize)]
pub struct Detected {
    /// Sniffed MIME.
    pub mime: String,
    pub media_kind: MediaKind,
    pub extension: Option<String>,
    /// Magic-byte match, when one was found.
    pub magic: Option<String>,
}

/// Read up to [`SNIFF_BYTES`] and return them together with a reader that
/// replays the head before the rest of the stream.
pub async fn sniff_reader(
    mut reader: localwayback_storage::BlobReader,
) -> Result<(Vec<u8>, localwayback_storage::BlobReader), IngestError> {
    use tokio::io::AsyncReadExt;
    let mut head = vec![0u8; SNIFF_BYTES];
    let mut filled = 0usize;
    while filled < head.len() {
        let n = reader
            .read(&mut head[filled..])
            .await
            .map_err(IngestError::Io)?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    head.truncate(filled);
    let replay = std::io::Cursor::new(head.clone());
    let chained = tokio::io::AsyncReadExt::chain(replay, reader);
    Ok((head, Box::pin(chained)))
}

pub fn detect(head: &[u8], filename: &str, claimed: Option<&str>) -> Detected {
    let magic = infer::get(head);
    let magic_mime = magic.map(|kind| kind.mime_type().to_string());
    let extension = magic
        .map(|kind| kind.extension().to_string())
        .or_else(|| file_extension(filename));

    let mime = magic_mime
        .or_else(|| {
            mime_guess::from_path(filename)
                .first_raw()
                .map(str::to_string)
        })
        .or_else(|| {
            if looks_like_text(head) {
                Some("text/plain".to_string())
            } else {
                None
            }
        })
        .or_else(|| {
            // Claimed MIME only breaks ties when nothing else matched; it is
            // recorded separately and never trusted as a sniff result.
            sanitize_claimed_mime(claimed)
        })
        .unwrap_or_else(|| "application/octet-stream".to_string());

    let media_kind = classify(&mime, filename, extension.as_deref());
    Detected {
        mime,
        media_kind,
        extension,
        magic: magic.map(|kind| kind.extension().to_string()),
    }
}

/// Validate a client-declared MIME string before storing it.
pub fn sanitize_claimed_mime(input: Option<&str>) -> Option<String> {
    let value = input?.trim();
    if value.is_empty() || value.len() > 255 {
        return None;
    }
    let lower = value.to_ascii_lowercase();
    if !lower.contains('/') {
        return None;
    }
    if !lower
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '+' | '-' | '.'))
    {
        return None;
    }
    Some(lower)
}

fn file_extension(filename: &str) -> Option<String> {
    let lower = filename.to_ascii_lowercase();
    if lower.ends_with(".warc.gz") {
        return Some("warc.gz".to_string());
    }
    std::path::Path::new(filename)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
}

fn looks_like_text(head: &[u8]) -> bool {
    if head.is_empty() || head.contains(&0) {
        return false;
    }
    std::str::from_utf8(head).is_ok()
}

const CODE_EXT: &[&str] = &[
    "rs", "py", "js", "mjs", "cjs", "ts", "tsx", "jsx", "go", "c", "h", "cc", "cpp", "hpp", "java",
    "kt", "rb", "php", "sh", "bash", "zsh", "fish", "sql", "css", "scss", "json", "yaml", "yml",
    "toml", "xml", "html", "htm",
];

const DOC_EXT: &[&str] = &["pdf", "doc", "docx", "odt", "rtf", "epub", "tex", "djvu"];

const ARCHIVE_EXT: &[&str] = &[
    "zip", "gz", "tgz", "bz2", "xz", "zst", "tar", "7z", "rar", "iso", "cab",
];

const DATASET_EXT: &[&str] = &[
    "csv", "tsv", "parquet", "avro", "npy", "npz", "sqlite", "db",
];

const SOFTWARE_EXT: &[&str] = &[
    "exe", "dll", "so", "dylib", "deb", "rpm", "apk", "msi", "appimage",
];

fn classify(mime: &str, filename: &str, extension: Option<&str>) -> MediaKind {
    let ext = extension.unwrap_or_default();
    let lower_name = filename.to_ascii_lowercase();

    if ext.starts_with("warc") || lower_name.ends_with(".warc") || lower_name.ends_with(".warc.gz")
    {
        return MediaKind::Warc;
    }
    if mime.starts_with("image/") {
        return MediaKind::Image;
    }
    if mime.starts_with("video/") {
        return MediaKind::Video;
    }
    if mime.starts_with("audio/") {
        return MediaKind::Audio;
    }
    if matches!(mime, "text/html" | "application/xhtml+xml") {
        return MediaKind::Webpage;
    }
    if CODE_EXT.contains(&ext) || mime == "application/javascript" || mime == "application/json" {
        return MediaKind::Code;
    }
    if ARCHIVE_EXT.contains(&ext) || mime.contains("zip") || mime.contains("tar") {
        return MediaKind::Archive;
    }
    if DOC_EXT.contains(&ext) || mime.starts_with("application/pdf") || mime.contains("word") {
        return MediaKind::Document;
    }
    if mime.starts_with("text/") {
        return MediaKind::Text;
    }
    if DATASET_EXT.contains(&ext) {
        return MediaKind::Dataset;
    }
    if SOFTWARE_EXT.contains(&ext) {
        return MediaKind::Software;
    }
    MediaKind::Other
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_png_by_magic_even_with_wrong_extension() {
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
        let detected = detect(png, "note.txt", Some("text/plain"));
        assert_eq!(detected.mime, "image/png");
        assert_eq!(detected.media_kind, MediaKind::Image);
        assert_eq!(detected.magic.as_deref(), Some("png"));
    }

    #[test]
    fn falls_back_to_extension_then_text() {
        let detected = detect(b"just some text\n", "notes.md", None);
        assert_eq!(detected.mime, "text/markdown");
        assert_eq!(detected.media_kind, MediaKind::Text);

        let detected = detect(b"hello\n", "unknown", None);
        assert_eq!(detected.mime, "text/plain");
        assert_eq!(detected.media_kind, MediaKind::Text);
    }

    #[test]
    fn hostile_claimed_mime_is_ignored() {
        assert_eq!(sanitize_claimed_mime(Some("text/html\r\nX-Evil: 1")), None);
        assert_eq!(sanitize_claimed_mime(Some("nope")), None);
        assert_eq!(
            sanitize_claimed_mime(Some("Application/JSON")),
            Some("application/json".to_string())
        );
        let detected = detect(&[], "x", Some("text/html\r\nX-Evil: 1"));
        assert_eq!(detected.mime, "application/octet-stream");
    }
}
