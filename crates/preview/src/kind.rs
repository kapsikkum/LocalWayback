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
    fn serde_round_trip() {
        let json = serde_json::to_string(&Kind::ArchiveTree).expect("serialize");
        assert_eq!(json, "\"archive_tree\"");
        let back: Kind = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, Kind::ArchiveTree);
    }
}
