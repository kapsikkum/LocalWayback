//! Derivative kinds and their cache key parameters.

use serde::{Deserialize, Serialize};

/// Every derivative this crate can produce.
///
/// A kind maps to a stable directory name and a fixed parameter set. Changing
/// encoding parameters must bump [`Kind::params_hash`] so old cache entries are
/// never mistaken for new ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    ImageThumb256,
    ImageThumb1024,
    VideoPoster,
    AudioWaveform,
    PdfPage1,
    PdfText,
    TextHighlight,
    MarkdownHtml,
    ArchiveTree,
    EpubContent,
    WarcRecords,
    FallbackPeek,
}

impl Kind {
    /// All kinds, in registry order.
    pub const ALL: [Kind; 12] = [
        Kind::ImageThumb256,
        Kind::ImageThumb1024,
        Kind::VideoPoster,
        Kind::AudioWaveform,
        Kind::PdfPage1,
        Kind::PdfText,
        Kind::TextHighlight,
        Kind::MarkdownHtml,
        Kind::ArchiveTree,
        Kind::EpubContent,
        Kind::WarcRecords,
        Kind::FallbackPeek,
    ];

    /// Whether eviction must leave the derivative alone. Small listing
    /// thumbnails are cheap to keep and expensive to lose from a browsing
    /// surface; capture thumbnails reuse [`Kind::ImageThumb256`], so they are
    /// pinned too.
    pub fn eviction_pinned(self) -> bool {
        matches!(
            self,
            Kind::ImageThumb256 | Kind::VideoPoster | Kind::PdfPage1
        )
    }

    /// Stable directory / metadata string.
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::ImageThumb256 => "image_thumb_256",
            Kind::ImageThumb1024 => "image_thumb_1024",
            Kind::VideoPoster => "video_poster",
            Kind::AudioWaveform => "audio_waveform",
            Kind::PdfPage1 => "pdf_page_1",
            Kind::PdfText => "pdf_text",
            Kind::TextHighlight => "text_highlight",
            Kind::MarkdownHtml => "markdown_html",
            Kind::ArchiveTree => "archive_tree",
            Kind::EpubContent => "epub_content",
            Kind::WarcRecords => "warc_records",
            Kind::FallbackPeek => "fallback_peek",
        }
    }

    /// Default MIME type. Renderers may return a different concrete type for
    /// the image kinds (PNG when alpha is present, JPEG otherwise); the actual
    /// type is always recorded in the derivative metadata.
    pub fn default_mime(self) -> &'static str {
        match self {
            Kind::ImageThumb256 | Kind::ImageThumb1024 => "image/png",
            Kind::VideoPoster => "image/jpeg",
            Kind::AudioWaveform | Kind::PdfPage1 => "image/png",
            Kind::PdfText | Kind::TextHighlight | Kind::FallbackPeek => "text/plain",
            Kind::MarkdownHtml => "text/html",
            Kind::ArchiveTree | Kind::EpubContent | Kind::WarcRecords => "application/json",
        }
    }

    /// Cache parameter descriptor. Bump the version prefix or the parameters
    /// when output changes, so stale files are never reused.
    pub fn params(self) -> &'static str {
        match self {
            Kind::ImageThumb256 => "v2|thumb=256|longest=1|orient=apply|fmt=auto",
            Kind::ImageThumb1024 => "v2|thumb=1024|longest=1|orient=apply|fmt=auto",
            Kind::VideoPoster => "v2|seek=1s-or-10pct|max=1024|fmt=jpeg|q=3",
            Kind::AudioWaveform => "v2|wave=800x120|fmt=png",
            Kind::PdfPage1 => "v2|page=1|dpi=96|fmt=png",
            Kind::PdfText => "v2|layout=1|cap=1MiB|enc=utf8",
            Kind::TextHighlight => "v2|cap=1MiB|escape=html|theme=base16-ocean.dark",
            Kind::MarkdownHtml => "v2|cap=1MiB|sanitise=ammonia",
            Kind::ArchiveTree => "v2|centraldir=1|guards=default",
            Kind::EpubContent => "v2|opf=1|cap=1MiB-per-chapter",
            Kind::WarcRecords => "v2|plain=1|maxrecords=20000",
            Kind::FallbackPeek => "v2|peek=4096|hex=1|text=1",
        }
    }

    /// Stable 16-hex cache parameter hash. Part of the derivative path.
    pub fn params_hash(self) -> String {
        let digest = blake3::hash(format!("localwayback-preview/v2|{}", self.params()).as_bytes());
        digest.to_hex()[..16].to_string()
    }
}

/// Map the server API's short name to a cache kind.
///
/// `text` resolves to the text highlighter; the server also tries the Markdown
/// and PDF-text kinds when that record is absent.
pub fn api_kind(name: &str) -> Option<Kind> {
    match name {
        "thumb256" => Some(Kind::ImageThumb256),
        "thumb1024" => Some(Kind::ImageThumb1024),
        "poster" => Some(Kind::VideoPoster),
        "waveform" => Some(Kind::AudioWaveform),
        "pdf_page1" => Some(Kind::PdfPage1),
        "text" => Some(Kind::TextHighlight),
        "archive" => Some(Kind::ArchiveTree),
        "epub" => Some(Kind::EpubContent),
        "warc" => Some(Kind::WarcRecords),
        "fallback" => Some(Kind::FallbackPeek),
        _ => None,
    }
}

/// Kinds that can satisfy the API's `text` preview, in preference order.
pub fn text_candidates() -> [Kind; 3] {
    [Kind::TextHighlight, Kind::MarkdownHtml, Kind::PdfText]
}

/// Primary API kind name and cache kind for an ingest hint.
///
/// The hint is advisory: the render job re-reads the item and the previewer
/// registry makes the real decision.
pub fn primary_for_media(
    media_kind: &str,
    mime: &str,
    filename: Option<&str>,
) -> (&'static str, Kind) {
    let ext = filename
        .and_then(|name| {
            name.rsplit_once('.')
                .map(|(_, ext)| ext.to_ascii_lowercase())
        })
        .unwrap_or_default();
    match media_kind {
        "image" => ("thumb1024", Kind::ImageThumb1024),
        "video" => ("poster", Kind::VideoPoster),
        "audio" => ("waveform", Kind::AudioWaveform),
        "archive" => ("archive", Kind::ArchiveTree),
        "warc" => ("warc", Kind::WarcRecords),
        "document" => {
            if mime == "application/pdf" || ext == "pdf" {
                ("pdf_page1", Kind::PdfPage1)
            } else if mime == "application/epub+zip" || ext == "epub" {
                ("epub", Kind::EpubContent)
            } else {
                ("text", Kind::TextHighlight)
            }
        }
        "text" | "code" | "markdown" => ("text", Kind::TextHighlight),
        _ => ("fallback", Kind::FallbackPeek),
    }
}

/// Map a MIME type to a file extension used for cache entries.
pub fn extension_for_mime(mime: &str) -> &'static str {
    match mime.split(';').next().unwrap_or(mime).trim() {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "text/html" => "html",
        "text/plain" => "txt",
        "application/json" => "json",
        "application/pdf" => "pdf",
        _ => "bin",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params_hash_is_stable_and_hex() {
        let h = Kind::ImageThumb256.params_hash();
        assert_eq!(h.len(), 16);
        assert!(h.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(h, Kind::ImageThumb256.params_hash());
        assert_ne!(h, Kind::ImageThumb1024.params_hash());
    }

    #[test]
    fn api_kinds_map_to_known_names() {
        assert_eq!(api_kind("thumb1024"), Some(Kind::ImageThumb1024));
        assert_eq!(api_kind("text"), Some(Kind::TextHighlight));
        assert_eq!(api_kind("nope"), None);
        assert_eq!(primary_for_media("image", "image/png", None).0, "thumb1024");
        assert_eq!(
            primary_for_media("document", "application/pdf", None).1,
            Kind::PdfPage1
        );
        assert_eq!(
            primary_for_media("document", "application/epub+zip", None).1,
            Kind::EpubContent
        );
        assert_eq!(primary_for_media("other", "x/y", None).0, "fallback");
    }

    #[test]
    fn serde_round_trip() {
        let json = serde_json::to_string(&Kind::ArchiveTree).expect("serialize");
        assert_eq!(json, "\"archive_tree\"");
        let back: Kind = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, Kind::ArchiveTree);
    }
}
