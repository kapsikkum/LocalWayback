//! Format identification and the archivist's at-risk register.
//!
//! `format_id` is a cheap, deterministic extension/MIME lookup. It is not a
//! replacement for magic-byte sniffing (`ingest::detect`); it answers the
//! narrower question "which format family does this name claim?" so the
//! at-risk report can group items without inventing rows.

use serde::Serialize;
use sqlx::{QueryBuilder, Sqlite, SqlitePool};

use crate::access::Access;
use crate::error::Result;
use crate::repos::items::{ITEM_COLUMNS_I, ItemRecord};

/// A format family that is hard to preserve or increasingly hard to open.
#[derive(Debug, Clone, Copy)]
pub struct AtRiskFormat {
    pub id: &'static str,
    pub label: &'static str,
    pub extensions: &'static [&'static str],
    pub mime_types: &'static [&'static str],
    pub reason: &'static str,
    pub migration: &'static str,
}

macro_rules! at_risk {
    ($id:literal, $label:literal, $ext:expr, $mime:expr, $reason:literal, $migration:literal) => {
        AtRiskFormat {
            id: $id,
            label: $label,
            extensions: $ext,
            mime_types: $mime,
            reason: $reason,
            migration: $migration,
        }
    };
}

/// Static register. Order is display order for equal counts.
pub static AT_RISK: &[AtRiskFormat] = &[
    at_risk!(
        "flash",
        "Adobe Flash",
        &["swf", "fla"],
        &["application/x-shockwave-flash", "application/futuresplash"],
        "The Flash player is end-of-life; interactive content no longer runs in current browsers.",
        "Emulate with Ruffle or convert to HTML5/video; preserve the original alongside the derivative."
    ),
    at_risk!(
        "shockwave",
        "Adobe Shockwave",
        &["dcr", "dir", "dxr"],
        &[
            "application/x-director",
            "application/x-shockwave-flash",
            "application/vnd.adobe.director"
        ],
        "Shockwave/Director authoring and playback are discontinued and platform-specific.",
        "Export to HTML5 or video where possible; keep a documented emulation recipe."
    ),
    at_risk!(
        "authorware",
        "Macromedia Authorware",
        &["aam", "aas", "a7r", "a8r"],
        &[
            "application/x-authorware-bin",
            "application/x-authorware-map",
            "application/x-authorware-seg"
        ],
        "Authorware runtime is discontinued and requires a legacy Windows environment.",
        "Capture a screen recording or migrate the course structure to a modern LMS format."
    ),
    at_risk!(
        "realmedia",
        "RealMedia",
        &["rm", "rmvb", "ra", "ram"],
        &[
            "application/vnd.rn-realmedia",
            "application/vnd.rn-realmedia-vbr",
            "audio/x-pn-realaudio"
        ],
        "RealPlayer codecs are abandoned and poorly supported by current decoders.",
        "Transcode to MP4/H.264 or WebM/Opus and record the conversion parameters."
    ),
    at_risk!(
        "quicktime",
        "QuickTime movie",
        &["mov", "qt"],
        &["video/quicktime"],
        "Legacy QuickTime codecs depend on deprecated Apple components.",
        "Transcode to MP4/H.264 or a preservation-grade FFV1/MKV master."
    ),
    at_risk!(
        "wordperfect",
        "WordPerfect",
        &["wpd", "wp", "wp5", "wp6", "wps"],
        &[
            "application/vnd.wordperfect",
            "application/wpd",
            "application/wordperfect"
        ],
        "Older WordPerfect revisions need specific versions of the application.",
        "Convert to ODT/PDF and retain the original bytes for provenance."
    ),
    at_risk!(
        "ms-word-97",
        "Microsoft Word 97–2003",
        &["doc", "dot"],
        &["application/msword"],
        "Binary Word files are read-only legacy documents in current office suites.",
        "Convert to DOCX or ODT; preserve macros separately and never execute them."
    ),
    at_risk!(
        "ms-excel-97",
        "Microsoft Excel 97–2003",
        &["xls", "xlt", "xla"],
        &["application/vnd.ms-excel"],
        "Binary Excel workbooks rely on a legacy parser and macro model.",
        "Convert to XLSX/ODS and record formulas and sheets before migration."
    ),
    at_risk!(
        "ms-powerpoint-97",
        "Microsoft PowerPoint 97–2003",
        &["ppt", "pot", "pps"],
        &["application/vnd.ms-powerpoint"],
        "Binary PowerPoint decks lose layout fidelity outside legacy viewers.",
        "Convert to PPTX/ODP or render a PDF alongside the original."
    ),
    at_risk!(
        "vrml",
        "VRML / early X3D",
        &["wrl", "vrml"],
        &["model/vrml", "x-world/x-vrml", "application/x-vrml"],
        "VRML browsers and plugins are effectively extinct.",
        "Convert to X3D or glTF; keep a static render for access."
    ),
];

/// Normalise an extension (without the dot, lower case).
pub fn normalize_extension(extension: &str) -> String {
    let value = extension
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    match value.as_str() {
        "jpeg" => "jpg".to_string(),
        "tif" => "tiff".to_string(),
        "htm" | "xhtml" => "html".to_string(),
        "mpeg" | "mpg" => "mpeg".to_string(),
        "oga" => "ogg".to_string(),
        other => other.to_string(),
    }
}

/// Extract the lower-case extension from a filename.
pub fn filename_extension(filename: &str) -> Option<String> {
    let lower = filename.trim().to_ascii_lowercase();
    if lower.ends_with(".warc.gz") {
        return Some("warc.gz".to_string());
    }
    std::path::Path::new(lower.as_str())
        .extension()
        .and_then(|ext| ext.to_str())
        .map(normalize_extension)
        .filter(|ext| !ext.is_empty())
}

fn normalize_mime(mime: &str) -> String {
    mime.split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// Resolve a stable format id from an extension and/or MIME type.
///
/// Known at-risk formats return their register id (`flash`, `quicktime`, …).
/// Everything else returns the normalised extension, the MIME type when no
/// extension is available, or `unknown`.
pub fn format_id(extension: Option<&str>, mime: Option<&str>) -> String {
    let ext = extension.map(normalize_extension).unwrap_or_default();
    let mime = mime.map(normalize_mime).unwrap_or_default();
    if let Some(format) = at_risk_format(Some(ext.as_str()), Some(mime.as_str())) {
        return format.id.to_string();
    }
    if !ext.is_empty() {
        return ext;
    }
    if !mime.is_empty() {
        return mime;
    }
    "unknown".to_string()
}

/// Return the at-risk entry for an extension or MIME type.
pub fn at_risk_format(
    extension: Option<&str>,
    mime: Option<&str>,
) -> Option<&'static AtRiskFormat> {
    let ext = extension.map(normalize_extension).unwrap_or_default();
    let mime = mime.map(normalize_mime).unwrap_or_default();
    AT_RISK.iter().find(|format| {
        (!ext.is_empty() && format.extensions.contains(&ext.as_str()))
            || (!mime.is_empty() && format.mime_types.contains(&mime.as_str()))
    })
}

pub fn at_risk_by_id(id: &str) -> Option<&'static AtRiskFormat> {
    AT_RISK.iter().find(|format| format.id == id)
}

#[derive(Debug, Clone, Serialize)]
pub struct AtRiskFormatCount {
    pub format_id: String,
    pub label: String,
    pub count: i64,
    pub bytes: i64,
    pub reason: String,
    pub migration: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AtRiskItem {
    pub item_id: String,
    pub title: String,
    pub filename: Option<String>,
    pub mime: Option<String>,
    pub size_bytes: i64,
    pub created_at: i64,
    pub format_id: String,
    pub label: String,
    pub reason: String,
    pub migration: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AtRiskReport {
    /// Every at-risk item, regardless of the display filter.
    pub total_items: i64,
    pub total_bytes: i64,
    /// Counts by at-risk format, also unfiltered.
    pub formats: Vec<AtRiskFormatCount>,
    /// Items matching the optional format filter.
    pub matching: i64,
    pub offset: i64,
    pub limit: i64,
    pub items: Vec<AtRiskItem>,
    pub next_offset: Option<i64>,
}

/// Count and page items whose extension or MIME type is on the at-risk list.
///
/// `format` accepts a register id (`flash`) or an extension (`swf`). An empty
/// or unknown filter still returns the honest zero when nothing matches.
pub async fn at_risk_report(
    pool: &SqlitePool,
    access: Access,
    format: Option<&str>,
    limit: i64,
    offset: i64,
) -> Result<AtRiskReport> {
    let offset = offset.max(0);
    let limit = if limit <= 0 { 50 } else { limit.clamp(1, 200) };
    let filter = format
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            at_risk_by_id(value)
                .map(|entry| entry.id.to_string())
                .unwrap_or_else(|| normalize_extension(value))
        });

    let rows = candidate_rows(pool, access).await?;
    let mut counts: Vec<AtRiskFormatCount> = Vec::new();
    let mut items = Vec::new();
    let mut total_items = 0i64;
    let mut total_bytes = 0i64;

    for row in rows {
        let extension = row
            .original_filename
            .as_deref()
            .and_then(filename_extension);
        let Some(format) = at_risk_format(extension.as_deref(), row.mime.as_deref()) else {
            continue;
        };
        let size = row.size_bytes.unwrap_or(0).max(0);
        total_items += 1;
        total_bytes = total_bytes.saturating_add(size);

        if let Some(entry) = counts.iter_mut().find(|entry| entry.format_id == format.id) {
            entry.count += 1;
            entry.bytes = entry.bytes.saturating_add(size);
        } else {
            counts.push(AtRiskFormatCount {
                format_id: format.id.to_string(),
                label: format.label.to_string(),
                count: 1,
                bytes: size,
                reason: format.reason.to_string(),
                migration: format.migration.to_string(),
            });
        }

        let matches_filter = match filter.as_deref() {
            None => true,
            // A register id selects exactly that format; anything else is
            // treated as an extension alias.
            Some(value) if at_risk_by_id(value).is_some() => format.id == value,
            Some(value) => extension
                .as_deref()
                .is_some_and(|ext| ext == value || format.extensions.contains(&ext)),
        };
        if !matches_filter {
            continue;
        }
        items.push(AtRiskItem {
            item_id: row.id,
            title: row.title,
            filename: row.original_filename,
            mime: row.mime,
            size_bytes: size,
            created_at: row.created_at,
            format_id: format.id.to_string(),
            label: format.label.to_string(),
            reason: format.reason.to_string(),
            migration: format.migration.to_string(),
        });
    }

    counts.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| b.bytes.cmp(&a.bytes))
            .then_with(|| a.label.cmp(&b.label))
    });
    let matching = i64::try_from(items.len()).unwrap_or(i64::MAX);
    let start = usize::try_from(offset)
        .unwrap_or(usize::MAX)
        .min(items.len());
    let end = start
        .saturating_add(usize::try_from(limit).unwrap_or(0))
        .min(items.len());
    let page: Vec<AtRiskItem> = items.drain(start..end).collect();
    let next_offset = if i64::try_from(end).unwrap_or(i64::MAX) < matching {
        Some(i64::try_from(end).unwrap_or(i64::MAX))
    } else {
        None
    };

    Ok(AtRiskReport {
        total_items,
        total_bytes,
        formats: counts,
        matching,
        offset,
        limit,
        items: page,
        next_offset,
    })
}

async fn candidate_rows(pool: &SqlitePool, access: Access) -> Result<Vec<ItemRecord>> {
    let mut query = QueryBuilder::<Sqlite>::new("SELECT ");
    query.push(ITEM_COLUMNS_I);
    query.push(" FROM items i WHERE ");
    query.push(access.item_clause("i", true));
    query.push(" AND (");
    let mut first = true;
    for format in AT_RISK {
        for extension in format.extensions {
            if !first {
                query.push(" OR ");
            }
            first = false;
            query
                .push("lower(COALESCE(i.original_filename, '')) LIKE ")
                .push_bind(format!("%.{extension}"));
        }
        for mime in format.mime_types {
            if !first {
                query.push(" OR ");
            }
            first = false;
            query
                .push("lower(COALESCE(i.mime, '')) = ")
                .push_bind(*mime);
        }
    }
    query.push(") ORDER BY i.created_at DESC, i.id DESC");
    Ok(query.build_query_as::<ItemRecord>().fetch_all(pool).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_known_and_unknown_formats() {
        assert_eq!(format_id(Some("SWF"), None), "flash");
        assert_eq!(
            format_id(Some(".swf"), Some("application/x-shockwave-flash")),
            "flash"
        );
        assert_eq!(format_id(Some("mov"), None), "quicktime");
        assert_eq!(format_id(Some("doc"), None), "ms-word-97");
        assert_eq!(format_id(Some("txt"), Some("text/plain")), "txt");
        assert_eq!(format_id(None, Some("text/plain")), "text/plain");
        assert_eq!(format_id(None, None), "unknown");
    }

    #[test]
    fn mime_only_match_still_finds_the_family() {
        let format = at_risk_format(None, Some("application/x-director")).expect("shockwave");
        assert_eq!(format.id, "shockwave");
    }

    #[test]
    fn modern_formats_are_not_at_risk() {
        assert!(at_risk_format(Some("mp4"), Some("video/mp4")).is_none());
        assert!(at_risk_format(Some("pdf"), Some("application/pdf")).is_none());
    }

    #[test]
    fn filename_extension_handles_case_and_warc_gz() {
        assert_eq!(filename_extension("MOVIE.MOV"), Some("mov".to_string()));
        assert_eq!(
            filename_extension("snapshot.warc.gz"),
            Some("warc.gz".to_string())
        );
    }
}
