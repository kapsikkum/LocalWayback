//! Owned view models for the reader screens.
//!
//! Templates never receive raw database rows. Everything is formatted and
//! classified here so Askama can keep auto-escaping on and handlers stay thin.

use localwayback_core::repos::collections::{CollectionRecord, CollectionSummary};
use localwayback_core::repos::items::{ItemRecord, OriginStat};
use localwayback_core::repos::replicas::ReplicaRecord;
use localwayback_core::repos::tags::{TagCount, TagRecord};
use time::OffsetDateTime;
use time::macros::format_description;

#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub items: String,
    pub captures: String,
    pub repos: String,
    pub tiers: String,
    pub bytes: String,
}

#[derive(Debug, Clone, Default)]
pub struct ItemView {
    pub id: String,
    pub title: String,
    pub description: Option<String>,
    pub original_filename: Option<String>,
    pub origin: String,
    pub origin_label: String,
    pub media_kind: String,
    pub media_label: String,
    pub media_icon: String,
    pub mime: String,
    pub size: String,
    pub size_bytes: i64,
    pub added: String,
    pub added_ms: i64,
    pub verified_css: String,
    pub verified_label: String,
    pub source_ref: Option<String>,
    pub pinned: bool,
    /// Cached listing thumbnail URL; templates fall back to `media_icon`.
    pub thumb: Option<String>,
}

impl ItemView {
    pub fn from_record(item: &ItemRecord) -> Self {
        let (verified_css, verified_label) = verification(&item.origin_verified);
        let kind = item
            .media_kind
            .clone()
            .unwrap_or_else(|| "other".to_string());
        Self {
            id: item.id.clone(),
            title: item.title.clone(),
            description: item.description.clone(),
            original_filename: item.original_filename.clone(),
            origin: origin_css(&item.origin),
            origin_label: origin_label(&item.origin),
            media_label: media_label(&kind),
            media_icon: media_icon(&kind),
            media_kind: kind,
            mime: item
                .mime
                .clone()
                .or_else(|| item.mime_claimed.clone())
                .unwrap_or_else(|| "application/octet-stream".to_string()),
            size: format_bytes(item.size_bytes.unwrap_or(0)),
            size_bytes: item.size_bytes.unwrap_or(0),
            added: format_date(item.created_at),
            added_ms: item.created_at,
            verified_css,
            verified_label,
            source_ref: item.source_ref.clone(),
            pinned: *item.pinned,
            thumb: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CaptureCardView {
    pub id: String,
    pub title: String,
    pub url: String,
    pub display: String,
    pub href: String,
    pub thumb: Option<String>,
    pub origin_label: String,
    pub origin_css: String,
    pub status: String,
}

impl CaptureCardView {
    pub fn from_record(capture: &localwayback_ia::CaptureRecord) -> Self {
        Self {
            id: capture.id.clone(),
            title: localwayback_ia::capture_display_title(capture),
            url: capture.original_url.clone(),
            display: capture.display_timestamp(),
            href: localwayback_ia::replay_path(&capture.timestamp_14, &capture.original_url),
            thumb: localwayback_ia::capture_thumb_url(capture),
            origin_label: capture_origin_label(&capture.origin),
            origin_css: capture_origin_css(&capture.origin),
            status: capture
                .status
                .map(|status| status.to_string())
                .unwrap_or_else(|| "—".to_string()),
        }
    }
}

pub fn capture_origin_label(origin: &str) -> String {
    match origin {
        "ia_wayback" | "ia_cdx" | "ia_item" => "Internet Archive".to_string(),
        "crawl" | "live_crawl" => "Crawl".to_string(),
        "warc_import" | "local_warc" | "warc" => "Upload/WARC".to_string(),
        "upload" | "folder_import" => "Upload".to_string(),
        "git" => "Git".to_string(),
        "torrent" => "Torrent".to_string(),
        "manual" => "Manual".to_string(),
        other => other.replace('_', " "),
    }
}

fn capture_origin_css(origin: &str) -> String {
    match origin {
        "ia_wayback" => "ia-wayback".to_string(),
        "ia_cdx" => "ia-item".to_string(),
        "crawl" | "live_crawl" => "crawl".to_string(),
        "warc_import" | "local_warc" => "warc".to_string(),
        _ => "ia-item".to_string(),
    }
}

#[derive(Debug, Clone, Default)]
pub struct ItemDetail {
    pub item: ItemView,
    pub provenance_json: Option<String>,
    pub visibility: String,
    pub tags: Vec<TagView>,
    pub collections: Vec<CollectionLink>,
    pub replicas: Vec<ReplicaView>,
    pub related: Vec<ItemView>,
    pub origin_checks: Vec<OriginCheckView>,
    pub preview: PreviewView,
    pub blake3: Option<String>,
    pub sha256: Option<String>,
    /// True when a takedown tombstoned the payload; metadata still renders.
    pub deleted: bool,
    pub takedown_notice: Option<String>,
    pub takedown_at: Option<String>,
    pub can_edit: bool,
    pub can_curate: bool,
    pub tags_input: String,
    pub tags_original: String,
    pub collection_value: String,
    pub collection_options: Vec<CollectionLink>,
}

#[derive(Debug, Clone, Default)]
pub struct PreviewView {
    pub state: String,
    pub thumb1024: Option<String>,
    pub thumb256: Option<String>,
    pub poster: Option<String>,
    pub waveform: Option<String>,
    pub pdf_page: Option<String>,
    pub text: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub truncated: bool,
    pub entries: Vec<PreviewEntryView>,
    pub chapters: Vec<PreviewChapterView>,
}

impl PreviewView {
    pub fn none() -> Self {
        Self {
            state: "none".to_string(),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PreviewEntryView {
    pub path: String,
    pub size: String,
    pub is_dir: bool,
    pub depth: usize,
}

#[derive(Debug, Clone, Default)]
pub struct PreviewChapterView {
    pub title: String,
    pub href: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, Default)]
pub struct CollectionLink {
    pub slug: String,
    pub name: String,
}

#[derive(Debug, Clone, Default)]
pub struct ReplicaView {
    pub tier: String,
    pub state: String,
    pub state_label: String,
    pub state_css: String,
    pub verified: String,
    pub bytes: String,
}

#[derive(Debug, Clone, Default)]
pub struct OriginCheckView {
    pub algorithm: String,
    pub expected: String,
    pub actual: String,
    pub verdict: String,
    pub verdict_css: String,
}

#[derive(Debug, Clone, Default)]
pub struct TagView {
    pub name: String,
    pub namespace: String,
    pub value: String,
    pub count: i64,
    pub count_label: String,
}

impl TagView {
    pub fn from_record(tag: &TagRecord) -> Self {
        Self {
            name: tag_name(&tag.namespace, &tag.value),
            namespace: tag.namespace.clone(),
            value: tag.value.clone(),
            count: 0,
            count_label: String::new(),
        }
    }

    pub fn from_count(tag: &TagCount) -> Self {
        Self {
            name: tag_name(&tag.namespace, &tag.value),
            namespace: tag.namespace.clone(),
            value: tag.value.clone(),
            count: tag.count,
            count_label: format_count(tag.count),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CollectionView {
    pub slug: String,
    pub name: String,
    pub description: String,
    pub count: i64,
    pub count_label: String,
    pub bytes: i64,
    pub bytes_label: String,
    pub parent_id: Option<String>,
    pub default_tier: Option<String>,
    pub depth: usize,
}

impl CollectionView {
    pub fn from_summary(collection: &CollectionSummary) -> Self {
        Self {
            slug: collection.slug.clone(),
            name: collection.name.clone(),
            description: collection.description.clone().unwrap_or_default(),
            count: collection.count,
            count_label: format_count(collection.count),
            bytes: collection.bytes,
            bytes_label: format_bytes(collection.bytes),
            parent_id: collection.parent_id.clone(),
            default_tier: collection.default_tier.clone(),
            depth: 0,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CollectionDetail {
    pub collection: CollectionView,
    pub parents: Vec<CollectionLink>,
    pub children: Vec<CollectionView>,
    pub items: Vec<ItemView>,
    pub origins: Vec<OriginView>,
    pub item_count: i64,
    pub item_count_label: String,
    pub total_bytes: String,
    pub visibility: String,
    pub can_curate: bool,
}

#[derive(Debug, Clone, Default)]
pub struct OriginView {
    pub key: String,
    pub label: String,
    pub css: String,
    pub count: i64,
    pub count_label: String,
    pub bytes: i64,
    pub bytes_label: String,
    pub pct: u32,
}

impl OriginView {
    pub fn from_stat(stat: &OriginStat, total_items: i64) -> Self {
        let pct = if total_items > 0 {
            ((stat.count.max(0) as u64).saturating_mul(100) / total_items.max(1) as u64) as u32
        } else {
            0
        };
        Self {
            key: stat.origin.clone(),
            label: origin_label(&stat.origin),
            css: origin_css(&stat.origin),
            count: stat.count,
            count_label: format_count(stat.count),
            bytes: stat.bytes,
            bytes_label: format_bytes(stat.bytes),
            pct,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct TierView {
    pub name: String,
    pub role: String,
    pub count: i64,
    pub count_label: String,
    pub writable: bool,
}

#[derive(Debug, Clone, Default)]
pub struct FacetView {
    pub key: String,
    pub label: String,
    pub count: i64,
    pub count_label: String,
    pub css: String,
    pub active: bool,
    pub href: String,
}

#[derive(Debug, Clone, Default)]
pub struct Segment {
    pub text: String,
    pub mark: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Highlighted {
    pub segments: Vec<Segment>,
}

#[derive(Debug, Clone, Default)]
pub struct SearchHit {
    pub item: ItemView,
    pub title: Highlighted,
    pub snippet: Highlighted,
}

#[derive(Debug, Clone, Default)]
pub struct SavedSearchView {
    pub id: String,
    pub name: String,
    pub query: String,
    pub filter_summary: String,
    pub run_href: String,
    pub has_feed: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SearchView {
    pub query: String,
    pub total: i64,
    pub total_label: String,
    pub elapsed: String,
    pub hits: Vec<SearchHit>,
    pub origins: Vec<FacetView>,
    pub media_kinds: Vec<FacetView>,
    pub tags: Vec<FacetView>,
    pub collections: Vec<FacetView>,
    pub active_origin: Option<String>,
    pub active_kind: Option<String>,
    pub active_tag: Option<String>,
    pub active_collection: Option<String>,
    pub clear_href: String,
    pub remove_origin_href: String,
    pub remove_kind_href: String,
    pub remove_tag_href: String,
    pub remove_collection_href: String,
    pub previous_href: String,
    pub next_href: String,
    pub offset: i64,
    pub limit: i64,
    pub page: i64,
    pub pages: i64,
    pub previous_offset: i64,
    pub next_offset: i64,
    pub saved: Vec<SavedSearchView>,
    pub can_save: bool,
    pub signed_in: bool,
    pub saved_id: Option<String>,
    pub saved_name: Option<String>,
    pub feed_rss: Option<String>,
    pub feed_atom: Option<String>,
}

pub fn origin_css(origin: &str) -> String {
    match origin {
        "ia_item" => "ia-item",
        "ia_wayback" => "ia-wayback",
        other => other,
    }
    .to_string()
}

pub fn origin_label(origin: &str) -> String {
    capture_origin_label(origin)
}

pub fn media_label(kind: &str) -> String {
    match kind {
        "audio" => "Audio",
        "image" => "Image",
        "video" => "Video",
        "document" => "Document",
        "text" => "Text",
        "web" => "Web page",
        "warc" => "Web archive",
        "code" => "Code",
        "archive" => "Archive",
        other => other,
    }
    .to_string()
}

pub fn media_icon(kind: &str) -> String {
    match kind {
        "audio" => "th-audio",
        "image" | "video" => "th-photo",
        "web" => "th-web",
        "warc" => "th-warc",
        "code" => "th-git",
        "document" | "text" | "archive" => "th-doc",
        _ => "th-doc",
    }
    .to_string()
}

pub fn verification(value: &str) -> (String, String) {
    match value {
        "verified" => ("ok".to_string(), "verified".to_string()),
        "mismatch" => ("bad".to_string(), "mismatch".to_string()),
        "not_published" => ("none s-dash".to_string(), "not published".to_string()),
        "not_checked" => ("none".to_string(), "not checked".to_string()),
        other => ("none".to_string(), other.to_string()),
    }
}

pub fn format_bytes(bytes: i64) -> String {
    if bytes < 0 {
        return "0 B".to_string();
    }
    let bytes = bytes as u64;
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    const TIB: u64 = GIB * 1024;
    if bytes >= TIB {
        format!("{:.2} TiB", bytes as f64 / TIB as f64)
    } else if bytes >= GIB {
        format!("{:.2} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_count(count: i64) -> String {
    let mut digits = count.max(0).to_string();
    let mut out = String::new();
    while digits.len() > 3 {
        let split = digits.len() - 3;
        let tail = digits.split_off(split);
        if out.is_empty() {
            out = tail;
        } else {
            out = format!("{tail},{out}");
        }
    }
    if out.is_empty() {
        digits
    } else {
        format!("{digits},{out}")
    }
}

pub fn format_date(ms: i64) -> String {
    let Some(stamp) = OffsetDateTime::from_unix_timestamp(ms / 1000).ok() else {
        return "unknown".to_string();
    };
    stamp
        .format(format_description!("[year]-[month]-[day]"))
        .unwrap_or_else(|_| "unknown".to_string())
}

/// [`format_datetime`] for templates, which pass references.
pub fn datetime(ms: &i64) -> String {
    format_datetime(*ms)
}

pub fn format_datetime(ms: i64) -> String {
    let Some(stamp) = OffsetDateTime::from_unix_timestamp(ms / 1000).ok() else {
        return "unknown".to_string();
    };
    stamp
        .format(format_description!(
            "[year]-[month]-[day] [hour]:[minute] UTC"
        ))
        .unwrap_or_else(|_| "unknown".to_string())
}

pub fn tag_name(namespace: &str, value: &str) -> String {
    if namespace.is_empty() {
        value.to_string()
    } else {
        format!("{namespace}:{value}")
    }
}

pub fn collection_depth(summary: &CollectionSummary, all: &[CollectionSummary]) -> usize {
    let mut depth = 0;
    let mut current = summary.parent_id.as_deref();
    while let Some(parent) = current {
        depth += 1;
        if depth > 32 {
            break;
        }
        current = all
            .iter()
            .find(|candidate| candidate.id == parent)
            .and_then(|candidate| candidate.parent_id.as_deref());
    }
    depth
}

pub fn collection_link(collection: &CollectionRecord) -> CollectionLink {
    CollectionLink {
        slug: collection.slug.clone(),
        name: collection.name.clone(),
    }
}

pub fn replica_view(replica: &ReplicaRecord) -> ReplicaView {
    let (state_css, state_label) = match replica.state.as_str() {
        "present" => ("ok".to_string(), "present".to_string()),
        "corrupt" => ("bad".to_string(), "corrupt".to_string()),
        "missing" => ("warn".to_string(), "missing".to_string()),
        other => ("none".to_string(), other.to_string()),
    };
    ReplicaView {
        tier: replica.tier.clone(),
        state: replica.state.clone(),
        state_label,
        state_css,
        verified: replica.verified_at.map(format_datetime).unwrap_or_default(),
        bytes: format_bytes(replica.bytes_on_disk.unwrap_or(0)),
    }
}

/// Split `text` into escaped-safe segments around case-insensitive matches of
/// `terms`. The template renders `<mark>` around marked segments; text always
/// goes through Askama's escaper.
pub fn highlight(text: &str, terms: &[String]) -> Highlighted {
    if terms.is_empty() || text.is_empty() {
        return Highlighted {
            segments: vec![Segment {
                text: text.to_string(),
                mark: false,
            }],
        };
    }
    let lowered = text.to_lowercase();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for term in terms {
        if term.is_empty() {
            continue;
        }
        let needle = term.to_lowercase();
        let mut start = 0;
        while let Some(found) = lowered[start..].find(&needle) {
            let from = start + found;
            let to = from + needle.len();
            if !ranges.iter().any(|(a, b)| from < *b && to > *a) {
                ranges.push((from, to));
            }
            start = to.max(from + 1);
            if start >= lowered.len() {
                break;
            }
        }
    }
    if ranges.is_empty() {
        return Highlighted {
            segments: vec![Segment {
                text: text.to_string(),
                mark: false,
            }],
        };
    }
    ranges.sort_unstable();
    let mut segments = Vec::new();
    let mut cursor = 0;
    for (from, to) in ranges {
        if from > cursor {
            segments.push(Segment {
                text: text[cursor..from].to_string(),
                mark: false,
            });
        }
        segments.push(Segment {
            text: text[from..to].to_string(),
            mark: true,
        });
        cursor = to;
    }
    if cursor < text.len() {
        segments.push(Segment {
            text: text[cursor..].to_string(),
            mark: false,
        });
    }
    Highlighted { segments }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_and_counts_are_readable() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(11), "11 B");
        assert_eq!(format_bytes(2 * 1024 * 1024), "2.0 MiB");
        assert_eq!(format_count(1_771), "1,771");
        assert_eq!(format_count(12), "12");
    }

    #[test]
    fn verification_maps_to_template_css() {
        assert_eq!(verification("verified"), ("ok".into(), "verified".into()));
        assert_eq!(
            verification("not_published"),
            ("none s-dash".into(), "not published".into())
        );
    }

    #[test]
    fn highlight_marks_terms_without_losing_text() {
        let hit = highlight("Barton Hall, Cornell", &["barton".into(), "cornell".into()]);
        let text: String = hit
            .segments
            .iter()
            .map(|segment| segment.text.as_str())
            .collect();
        assert_eq!(text, "Barton Hall, Cornell");
        assert_eq!(
            hit.segments.iter().filter(|segment| segment.mark).count(),
            2
        );
    }

    #[test]
    fn highlight_is_all_plain_without_terms() {
        let hit = highlight("plain", &[]);
        assert_eq!(hit.segments.len(), 1);
        assert!(!hit.segments[0].mark);
    }
}
