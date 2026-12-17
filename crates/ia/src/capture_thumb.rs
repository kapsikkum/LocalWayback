//! Capture titles and thumbnails parsed from archived HTML.
//!
//! No live web request is made: the HTML payload is read from the blob store,
//! its chosen image resource is looked up among the capture index's own rows,
//! and the existing image previewer renders a 256px thumbnail into the
//! derivative cache. The cache key (BLAKE3 of the image bytes) is stored in
//! `web_captures.thumb_blob_hash`.

use std::collections::HashSet;
use std::time::Duration;

use localwayback_core::jobs::JobEnqueuer;
use localwayback_preview::{BlobReader, Kind, PreviewError, PreviewRequest, PreviewService};
use localwayback_storage::StorageRouter;
use serde::Serialize;
use sqlx::AnyPool;
use tracing::warn;
use url::Url;

use crate::error::{IaError, Result};
use crate::jobs::CAPTURE_THUMB;
use crate::replay;
use crate::repo::{self, CaptureRecord};

/// Upper bound for reading one HTML or image payload into memory for a thumb.
const MAX_CAPTURE_THUMB_BYTES: u64 = 16 * 1024 * 1024;
/// Only the head of an HTML document is scanned for title/image hints.
const MAX_HINT_BYTES: usize = 256 * 1024;
/// Wall-clock budget for the blocking HTML hint parser.
const PARSE_TIMEOUT: Duration = Duration::from_secs(3);

/// Parsed HTML hints used to choose a thumbnail resource.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HtmlHints {
    pub title: Option<String>,
    pub og_image: Option<String>,
    pub twitter_image: Option<String>,
    pub first_large_img: Option<String>,
    pub favicon: Option<String>,
}

/// Result of a thumbnail pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ThumbOutcome {
    pub title: Option<String>,
    pub thumb_blob_hash: Option<String>,
    #[serde(skip)]
    pub updated: bool,
}

/// One backfill page result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct BackfillReport {
    pub scanned: usize,
    pub updated: usize,
    pub last_cursor: Option<String>,
}

/// Public URL of a capture's cached thumbnail, when it has one.
pub fn capture_thumb_url(capture: &CaptureRecord) -> Option<String> {
    capture
        .thumb_blob_hash
        .as_ref()
        .map(|_| format!("/api/v1/captures/{}/thumb", capture.id))
}

/// Human title for a capture: parsed `<title>`, else its original URL.
pub fn capture_display_title(capture: &CaptureRecord) -> String {
    capture
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| capture.original_url.clone())
}

/// True when a MIME type is HTML or XHTML.
pub fn is_html_mime(mime: Option<&str>) -> bool {
    let Some(mime) = mime else {
        return false;
    };
    let essence = mime
        .split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase();
    matches!(essence.as_str(), "text/html" | "application/xhtml+xml")
}

/// True when a MIME type is an image format the thumbnail previewer accepts.
pub fn is_image_mime(mime: Option<&str>) -> bool {
    let Some(mime) = mime else {
        return false;
    };
    mime.split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase()
        .starts_with("image/")
}

/// True when a capture looks like an HTML document by MIME or URL suffix.
pub fn looks_like_html(mime: Option<&str>, url: &str) -> bool {
    if is_html_mime(mime) {
        return true;
    }
    let path = Url::parse(url)
        .ok()
        .map(|url| url.path().to_ascii_lowercase())
        .unwrap_or_else(|| url.to_ascii_lowercase());
    [".html", ".htm", ".xhtml"]
        .iter()
        .any(|suffix| path.ends_with(suffix))
}

/// Enqueue a capture thumbnail job after an HTML capture payload is stored.
/// Does nothing when previews are disabled or another active job owns the
/// capture's dedupe key.
pub async fn maybe_enqueue_capture_thumb(
    enqueuer: Option<&dyn JobEnqueuer>,
    capture_id: &str,
    mime: Option<&str>,
    previews_enabled: bool,
) {
    if !previews_enabled || !is_html_mime(mime) {
        return;
    }
    let Some(enqueuer) = enqueuer else {
        return;
    };
    let payload = serde_json::json!({ "capture_id": capture_id });
    let dedupe_key = format!("capture_thumb:{capture_id}");
    if let Err(err) = enqueuer
        .enqueue_job_deduped(CAPTURE_THUMB, &payload, 15, &dedupe_key)
        .await
    {
        warn!(
            capture = %capture_id,
            error = %err,
            "could not enqueue capture_thumb"
        );
    }
}

/// Re-try pages from one WARC or crawl run after its image resources are all
/// indexed.
pub async fn requeue_html_captures_for_source_ref(
    pool: &AnyPool,
    enqueuer: Option<&dyn JobEnqueuer>,
    source_ref: &str,
    previews_enabled: bool,
    limit: i64,
) -> Result<usize> {
    if !previews_enabled {
        return Ok(0);
    }
    let Some(enqueuer) = enqueuer else {
        return Ok(0);
    };
    let rows = repo::html_captures_missing_thumb_by_source_ref(pool, source_ref, limit).await?;
    let mut enqueued = 0usize;
    for row in rows {
        repo::clear_capture_thumb_checked(pool, &row.id).await?;
        maybe_enqueue_capture_thumb(
            Some(enqueuer),
            &row.id,
            row.mime.as_deref().or(Some("text/html")),
            true,
        )
        .await;
        enqueued += 1;
    }
    Ok(enqueued)
}

/// Re-try HTML pages on the same host when an image capture is indexed.
/// Only pages checked before the image capture time are reconsidered.
pub async fn requeue_html_captures_for_host(
    pool: &AnyPool,
    enqueuer: Option<&dyn JobEnqueuer>,
    url: &str,
    previews_enabled: bool,
    checked_before_ms: i64,
    limit: i64,
) -> Result<usize> {
    let Some(prefix) = host_url_key_prefix(url) else {
        return Ok(0);
    };
    requeue_html_captures_for_host_prefix(
        pool,
        enqueuer,
        &prefix,
        previews_enabled,
        checked_before_ms,
        limit,
    )
    .await
}

/// Re-try HTML pages in a precomputed host prefix range.
pub async fn requeue_html_captures_for_host_prefix(
    pool: &AnyPool,
    enqueuer: Option<&dyn JobEnqueuer>,
    url_key_prefix: &str,
    previews_enabled: bool,
    checked_before_ms: i64,
    limit: i64,
) -> Result<usize> {
    if !previews_enabled {
        return Ok(0);
    }
    let Some(enqueuer) = enqueuer else {
        return Ok(0);
    };
    let rows = repo::html_captures_missing_thumb_by_url_prefix(
        pool,
        url_key_prefix,
        checked_before_ms,
        limit,
    )
    .await?;
    let mut enqueued = 0usize;
    for row in rows {
        repo::clear_capture_thumb_checked(pool, &row.id).await?;
        maybe_enqueue_capture_thumb(
            Some(enqueuer),
            &row.id,
            row.mime.as_deref().or(Some("text/html")),
            true,
        )
        .await;
        enqueued += 1;
    }
    Ok(enqueued)
}

pub fn host_url_key_prefix(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    let host = match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    crate::canonical::host_key(&host)
}

fn truncate_utf8(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

fn charset_from_content_type(content_type: &str) -> Option<String> {
    let lower = content_type.to_ascii_lowercase();
    let idx = lower.find("charset=")?;
    let rest = content_type[idx + "charset=".len()..].trim_start_matches([' ', '\t', '"', '\'']);
    let label: String = rest
        .chars()
        .take_while(|ch| !ch.is_ascii_whitespace() && !matches!(*ch, ';' | '"' | '\'' | '>'))
        .collect();
    (!label.is_empty()).then_some(label)
}

fn charset_label(content_type: Option<&str>, bytes: &[u8]) -> Option<String> {
    if let Some(label) = content_type.and_then(charset_from_content_type) {
        return Some(label);
    }
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]);
    let lower = head.to_ascii_lowercase();
    let idx = lower.find("charset")?;
    let rest = head[idx + "charset".len()..].trim_start_matches([' ', '\t']);
    let rest = rest.strip_prefix('=')?;
    let rest = rest.trim_start_matches([' ', '\t', '"', '\'']);
    let label: String = rest
        .chars()
        .take_while(|ch| !ch.is_ascii_whitespace() && !matches!(*ch, ';' | '"' | '\'' | '>' | '/'))
        .collect();
    (!label.is_empty()).then_some(label)
}

/// Decode the first 256 KiB of an HTML body using its declared charset, with
/// UTF-8 lossy as the fallback.
fn decode_html_prefix(bytes: &[u8], content_type: Option<&str>) -> String {
    let slice = &bytes[..bytes.len().min(MAX_HINT_BYTES)];
    let label = charset_label(content_type, slice);
    if let Some(label) = label
        && !label.to_ascii_lowercase().starts_with("utf-16")
        && let Some(encoding) = encoding_rs::Encoding::for_label(label.as_bytes())
    {
        return encoding.decode_without_bom_handling(slice).0.into_owned();
    }
    String::from_utf8_lossy(slice).into_owned()
}

/// Parse `<title>`, Open Graph/Twitter image metadata, the first reasonably
/// large `<img>` and a favicon `<link>` from an HTML document.
///
/// Only the first 256 KiB are inspected, tag/entity scanning is linear, and
/// malformed pages do not fail the job.
pub fn parse_html_hints(html: &str) -> HtmlHints {
    let html = truncate_utf8(html, MAX_HINT_BYTES);
    let lower = html.to_ascii_lowercase();
    let mut hints = HtmlHints::default();
    let bytes = lower.as_bytes();
    let mut index = 0usize;
    // Compute the first closing title tag once; repeated `<title>` tags must
    // not re-scan the rest of the document.
    let title_close = lower
        .find("</title")
        .and_then(|pos| lower[pos..].find('>').map(|gt| (pos, pos + gt + 1)));

    while index < bytes.len() {
        let Some(rel) = lower[index..].find('<') else {
            break;
        };
        let start = index + rel;
        if lower[start..].starts_with("<!--") {
            index = lower[start + 4..]
                .find("-->")
                .map(|end| start + 4 + end + 3)
                .unwrap_or(bytes.len());
            continue;
        }
        let Some(end_rel) = find_tag_end(&lower, start + 1) else {
            break;
        };
        let inner = html[start + 1..end_rel].trim();
        index = end_rel + 1;

        if inner.is_empty() || inner.starts_with('!') || inner.starts_with('?') {
            continue;
        }
        if inner.starts_with('/') {
            continue;
        }
        let (name, attr_src) = split_tag_name(inner);
        if name.is_empty() {
            continue;
        }
        if name == "title" {
            if hints.title.is_none()
                && let Some((close, close_end)) = title_close
                && close >= index
            {
                let raw = &html[index..close];
                hints.title = clean_text(&decode_entities(raw));
                index = close_end;
            }
            continue;
        }
        if !matches!(name.as_str(), "meta" | "link" | "img") {
            continue;
        }
        let attrs = parse_attrs(attr_src);

        match name.as_str() {
            "meta" => {
                let key = attr(&attrs, "property")
                    .or_else(|| attr(&attrs, "name"))
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let content = attr(&attrs, "content").map(decode_entities);
                let content = content.as_deref().map(str::trim);
                let Some(content) = content.filter(|value| !value.is_empty()) else {
                    continue;
                };
                if matches!(
                    key.as_str(),
                    "og:image" | "og:image:url" | "og:image:secure_url"
                ) && hints.og_image.is_none()
                {
                    hints.og_image = Some(content.to_string());
                } else if matches!(key.as_str(), "twitter:image" | "twitter:image:src")
                    && hints.twitter_image.is_none()
                {
                    hints.twitter_image = Some(content.to_string());
                }
            }
            "link" => {
                let rel = attr(&attrs, "rel").unwrap_or("").to_ascii_lowercase();
                let is_icon = rel
                    .split_ascii_whitespace()
                    .any(|token| token == "icon" || token == "shortcut");
                if is_icon
                    && hints.favicon.is_none()
                    && let Some(href) = attr(&attrs, "href")
                {
                    let href = decode_entities(href);
                    if is_httpish_resource(&href) {
                        hints.favicon = Some(href.trim().to_string());
                    }
                }
            }
            "img" => {
                if hints.first_large_img.is_some() {
                    continue;
                }
                let Some(src) = attr(&attrs, "src").or_else(|| attr(&attrs, "data-src")) else {
                    continue;
                };
                let src = decode_entities(src);
                if !is_httpish_resource(&src) {
                    continue;
                }
                if img_is_large(&attrs) {
                    hints.first_large_img = Some(src.trim().to_string());
                }
            }
            _ => {}
        }
    }
    hints
}

/// Resolve the hinted image resources against the capture URL, in priority
/// order: og:image, twitter:image, first large img, favicon.
pub fn resolve_image_candidates(hints: &HtmlHints, base_url: &str) -> Vec<String> {
    let base = Url::parse(base_url).ok();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in [
        hints.og_image.as_deref(),
        hints.twitter_image.as_deref(),
        hints.first_large_img.as_deref(),
        hints.favicon.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        let raw = raw.trim();
        if raw.is_empty() || raw.starts_with("data:") || raw.starts_with("javascript:") {
            continue;
        }
        let resolved = match &base {
            Some(base) => base.join(raw).ok(),
            None => Url::parse(raw).ok(),
        };
        let Some(url) = resolved else {
            continue;
        };
        if !matches!(url.scheme(), "http" | "https") {
            continue;
        }
        let url = url.to_string();
        if url != base_url && seen.insert(url.clone()) {
            out.push(url);
        }
    }
    out
}

fn find_tag_end(lower: &str, mut index: usize) -> Option<usize> {
    let bytes = lower.as_bytes();
    let mut quote: Option<u8> = None;
    while index < bytes.len() {
        let byte = bytes[index];
        match quote {
            Some(active) if byte == active => quote = None,
            Some(_) => {}
            None if byte == b'\'' || byte == b'"' => quote = Some(byte),
            None if byte == b'>' => return Some(index),
            None => {}
        }
        index += 1;
    }
    None
}

fn split_tag_name(inner: &str) -> (String, &str) {
    let mut name_end = 0usize;
    for (offset, ch) in inner.char_indices() {
        if ch.is_ascii_whitespace() || ch == '/' {
            break;
        }
        name_end = offset + ch.len_utf8();
    }
    let name = inner[..name_end].to_ascii_lowercase();
    (name, &inner[name_end..])
}

fn parse_attrs(source: &str) -> Vec<(String, String)> {
    let bytes = source.as_bytes();
    let mut attrs = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        while index < bytes.len() && (bytes[index].is_ascii_whitespace() || bytes[index] == b'/') {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        let name_start = index;
        while index < bytes.len()
            && !bytes[index].is_ascii_whitespace()
            && bytes[index] != b'='
            && bytes[index] != b'/'
        {
            index += 1;
        }
        let name = source[name_start..index].to_ascii_lowercase();
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let mut value = String::new();
        if index < bytes.len() && bytes[index] == b'=' {
            index += 1;
            while index < bytes.len() && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            if index < bytes.len() && (bytes[index] == b'"' || bytes[index] == b'\'') {
                let quote = bytes[index];
                index += 1;
                let value_start = index;
                while index < bytes.len() && bytes[index] != quote {
                    index += 1;
                }
                value = source[value_start..index].to_string();
                if index < bytes.len() {
                    index += 1;
                }
            } else {
                let value_start = index;
                while index < bytes.len() && !bytes[index].is_ascii_whitespace() {
                    index += 1;
                }
                value = source[value_start..index].to_string();
            }
        }
        if !name.is_empty() {
            attrs.push((name, value));
        }
    }
    attrs
}

fn attr<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn img_is_large(attrs: &[(String, String)]) -> bool {
    let width = attr(attrs, "width").and_then(parse_dimension);
    let height = attr(attrs, "height").and_then(parse_dimension);
    match (width, height) {
        (None, None) => true,
        (Some(w), None) => w >= 100,
        (None, Some(h)) => h >= 100,
        (Some(w), Some(h)) => w >= 100 || h >= 100,
    }
}

fn parse_dimension(value: &str) -> Option<u32> {
    let digits: String = value
        .trim()
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

fn is_httpish_resource(raw: &str) -> bool {
    let raw = raw.trim();
    !raw.is_empty()
        && !raw.starts_with("data:")
        && !raw.starts_with("javascript:")
        && !raw.starts_with('#')
}

fn clean_text(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|ch| !ch.is_control() && !is_format_char(*ch))
        .collect();
    let collapsed: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(512).collect())
}

/// Unicode format characters (`Cf`): bidi controls, zero-width marks and
/// similar invisible spoofing characters.
fn is_format_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0001}'
            | '\u{E0020}'..='\u{E007F}'
    )
}

/// Decode an HTML character reference. The outer `None` means unrecognised
/// (keep the literal `&`); `Some(None)` means a NUL reference that contributes
/// nothing.
fn decode_entity(entity: &str) -> Option<Option<char>> {
    match entity {
        "amp" => Some(Some('&')),
        "lt" => Some(Some('<')),
        "gt" => Some(Some('>')),
        "quot" => Some(Some('"')),
        "apos" => Some(Some('\'')),
        "nbsp" => Some(Some(' ')),
        _ => {
            if let Some(hex) = entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
            {
                if hex.is_empty()
                    || hex.len() > 8
                    || !hex.bytes().all(|byte| byte.is_ascii_hexdigit())
                {
                    return None;
                }
                let value = u32::from_str_radix(hex, 16).ok()?;
                if value == 0 {
                    return Some(None);
                }
                let ch = char::from_u32(value)?;
                return Some(Some(ch));
            }
            if let Some(dec) = entity.strip_prefix('#') {
                if dec.is_empty()
                    || dec.len() > 10
                    || !dec.bytes().all(|byte| byte.is_ascii_digit())
                {
                    return None;
                }
                let value = dec.parse::<u32>().ok()?;
                if value == 0 {
                    return Some(None);
                }
                let ch = char::from_u32(value)?;
                return Some(Some(ch));
            }
            None
        }
    }
}

fn decode_entities(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(idx) = rest.find('&') {
        out.push_str(&rest[..idx]);
        let tail = &rest[idx..];
        let bytes = tail.as_bytes();
        // Search for ';' only within the next 12 bytes (bounded entity length).
        let scan_end = bytes.len().min(13);
        let semi = bytes[1..scan_end]
            .iter()
            .position(|byte| *byte == b';')
            .map(|pos| pos + 1);
        let Some(end) = semi else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        let entity = &tail[1..end];
        match decode_entity(entity) {
            Some(Some(ch)) => {
                out.push(ch);
                rest = &tail[end + 1..];
            }
            Some(None) => {
                rest = &tail[end + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Process one capture: parse the HTML, store its title, pick an image
/// resource that is itself archived, render the image previewer and store the
/// thumbnail cache key.
pub async fn process_capture_thumb(
    previews: &PreviewService,
    router: &StorageRouter,
    pool: &AnyPool,
    capture_id: &str,
) -> Result<ThumbOutcome> {
    let Some(capture) = repo::get(pool, capture_id).await? else {
        return Ok(ThumbOutcome::default());
    };
    if capture.thumb_blob_hash.is_some() {
        return Ok(ThumbOutcome {
            title: capture.title.clone(),
            thumb_blob_hash: capture.thumb_blob_hash.clone(),
            updated: false,
        });
    }
    if !*capture.payload_present && capture.warc_blob_hash.is_none() {
        repo::mark_capture_thumb_checked(pool, capture_id).await?;
        return Ok(ThumbOutcome::default());
    }

    let max_bytes = previews
        .config()
        .max_input_bytes
        .min(MAX_CAPTURE_THUMB_BYTES);
    let mut loader = replay::PayloadLoader::new(router, pool, max_bytes);
    let html_payload = match loader.load(&capture).await {
        Ok(payload) => payload,
        Err(IaError::NoPayload(_) | IaError::PayloadTooLarge(_)) => {
            repo::mark_capture_thumb_checked(pool, capture_id).await?;
            return Ok(ThumbOutcome::default());
        }
        Err(err) => return Err(err),
    };
    let content_type = html_payload
        .content_type
        .clone()
        .or_else(|| capture.mime.clone());
    if !looks_like_html(content_type.as_deref(), &capture.original_url) {
        repo::mark_capture_thumb_checked(pool, capture_id).await?;
        return Ok(ThumbOutcome::default());
    }

    let body = html_payload.body;
    let hint_content_type = content_type.clone();
    let hints = match tokio::time::timeout(
        PARSE_TIMEOUT,
        tokio::task::spawn_blocking(move || {
            let html = decode_html_prefix(&body, hint_content_type.as_deref());
            parse_html_hints(&html)
        }),
    )
    .await
    {
        Ok(Ok(hints)) => hints,
        Ok(Err(err)) => {
            warn!(capture = %capture_id, error = %err, "capture hint parser panicked");
            HtmlHints::default()
        }
        Err(_) => {
            warn!(capture = %capture_id, "capture hint parser timed out");
            HtmlHints::default()
        }
    };
    let title = hints.title.clone();
    if let Some(title) = title.as_deref() {
        repo::set_capture_thumbnail(pool, capture_id, Some(title), None).await?;
    }

    let candidates = resolve_image_candidates(&hints, &capture.original_url);
    for candidate in candidates {
        let Some(resource) = find_resource_capture(pool, &candidate, &capture.timestamp_14).await?
        else {
            continue;
        };
        if !*resource.payload_present && resource.warc_blob_hash.is_none() {
            continue;
        }
        let image_payload = match loader.load(&resource).await {
            Ok(payload) => payload,
            Err(_) => continue,
        };
        let Some((mime, extension)) = image_type(
            image_payload.content_type.as_deref(),
            resource.mime.as_deref(),
            &resource.original_url,
            &image_payload.body,
        ) else {
            continue;
        };
        let hash = blake3::hash(&image_payload.body).to_hex().to_string();
        if previews
            .cached(&hash, Kind::ImageThumb256)
            .await
            .ok()
            .flatten()
            .is_none()
        {
            let filename = url_filename(&resource.original_url, &extension);
            let size = u64::try_from(image_payload.body.len()).unwrap_or(u64::MAX);
            let request = PreviewRequest {
                blob_hash: &hash,
                mime: &mime,
                media_kind: "image",
                filename: Some(&filename),
                size,
            };
            let reader = BlobReader::new(std::io::Cursor::new(image_payload.body));
            match previews.render(&request, reader).await {
                Ok(_) => {}
                Err(
                    err @ (PreviewError::Busy(_)
                    | PreviewError::Timeout { .. }
                    | PreviewError::Io(_)),
                ) => return Err(err.into()),
                Err(_) => continue,
            }
        }
        if previews
            .cached(&hash, Kind::ImageThumb256)
            .await
            .ok()
            .flatten()
            .is_none()
        {
            continue;
        }
        repo::set_capture_thumbnail(pool, capture_id, title.as_deref(), Some(&hash)).await?;
        repo::mark_capture_thumb_checked(pool, capture_id).await?;
        return Ok(ThumbOutcome {
            title,
            thumb_blob_hash: Some(hash),
            updated: true,
        });
    }

    if let Some(title) = title.as_deref() {
        repo::set_capture_thumbnail(pool, capture_id, Some(title), None).await?;
    }
    repo::mark_capture_thumb_checked(pool, capture_id).await?;
    Ok(ThumbOutcome {
        title,
        thumb_blob_hash: None,
        updated: false,
    })
}

/// Backfill one page of untried HTML captures, ordered by capture id.
pub async fn backfill_capture_thumbs_page(
    previews: &PreviewService,
    router: &StorageRouter,
    pool: &AnyPool,
    after: Option<&str>,
    limit: i64,
) -> Result<BackfillReport> {
    let limit = limit.clamp(1, 500);
    let rows = repo::list_thumb_candidates(pool, after, limit).await?;
    let scanned = rows.len();
    let last_cursor = rows.last().map(|row| row.id.clone());
    let mut updated = 0usize;
    for row in rows {
        match process_capture_thumb(previews, router, pool, &row.id).await {
            Ok(outcome) if outcome.updated => updated += 1,
            Ok(_) => {}
            Err(err) => {
                warn!(capture = %row.id, error = %err, "capture thumbnail backfill failed");
            }
        }
    }
    Ok(BackfillReport {
        scanned,
        updated,
        last_cursor,
    })
}

/// Backfill helper for existing HTML captures that still lack a thumbnail.
pub async fn backfill_capture_thumbs(
    previews: &PreviewService,
    router: &StorageRouter,
    pool: &AnyPool,
    limit: i64,
) -> Result<usize> {
    Ok(
        backfill_capture_thumbs_page(previews, router, pool, None, limit)
            .await?
            .updated,
    )
}

async fn find_resource_capture(
    pool: &AnyPool,
    url: &str,
    timestamp_14: &str,
) -> Result<Option<CaptureRecord>> {
    let keys = crate::canonical::url_key_variants(url);
    if keys.is_empty() {
        return Ok(None);
    }
    let rows = repo::list_for_keys(pool, &keys, 100).await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let target = timestamp_14.parse::<u64>().unwrap_or(0);
    let distance = |row: &CaptureRecord| {
        row.timestamp_14
            .parse::<u64>()
            .unwrap_or(target)
            .abs_diff(target)
    };
    let has_payload = |row: &&CaptureRecord| *row.payload_present || row.warc_blob_hash.is_some();
    let with_payload: Vec<&CaptureRecord> = rows.iter().filter(has_payload).collect();
    if !with_payload.is_empty() {
        return Ok(with_payload
            .into_iter()
            .min_by_key(|row| distance(row))
            .cloned());
    }
    Ok(rows.into_iter().min_by_key(|row| distance(row)))
}

fn image_type(
    content_type: Option<&str>,
    capture_mime: Option<&str>,
    url: &str,
    body: &[u8],
) -> Option<(String, String)> {
    if let Some((mime, ext)) = sniff_image(body) {
        return Some((mime.to_string(), ext.to_string()));
    }
    for mime in [content_type, capture_mime].into_iter().flatten() {
        if let Some((mime, ext)) = normalize_image_mime(mime) {
            return Some((mime.to_string(), ext.to_string()));
        }
    }
    let path = Url::parse(url).ok().map(|url| url.path().to_string())?;
    let ext = path.rsplit_once('.')?.1.to_ascii_lowercase();
    let mime = match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        _ => return None,
    };
    Some((mime.to_string(), ext))
}

fn sniff_image(body: &[u8]) -> Option<(&'static str, &'static str)> {
    if body.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(("image/png", "png"));
    }
    if body.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(("image/jpeg", "jpg"));
    }
    if body.starts_with(b"GIF87a") || body.starts_with(b"GIF89a") {
        return Some(("image/gif", "gif"));
    }
    if body.len() >= 12 && &body[0..4] == b"RIFF" && &body[8..12] == b"WEBP" {
        return Some(("image/webp", "webp"));
    }
    if body.starts_with(b"BM") {
        return Some(("image/bmp", "bmp"));
    }
    None
}

fn normalize_image_mime(mime: &str) -> Option<(&'static str, &'static str)> {
    let essence = mime
        .split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase();
    Some(match essence.as_str() {
        "image/jpeg" | "image/jpg" => ("image/jpeg", "jpg"),
        "image/png" => ("image/png", "png"),
        "image/webp" => ("image/webp", "webp"),
        "image/gif" => ("image/gif", "gif"),
        "image/bmp" | "image/x-ms-bmp" => ("image/bmp", "bmp"),
        _ => return None,
    })
}

fn url_filename(url: &str, extension: &str) -> String {
    let name = Url::parse(url)
        .ok()
        .and_then(|url| {
            url.path_segments()
                .and_then(|mut segments| segments.next_back().map(str::to_string))
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("image.{extension}"));
    if name.contains('.') {
        name
    } else {
        format!("{name}.{extension}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn parses_title_and_candidate_priority() {
        let html = r#"<!doctype html>
<html><head>
<title>  Archive &amp; Recall  </title>
<meta content="https://cdn.example.org/og.png" property="og:image">
<meta name="twitter:image" content="/tw.jpg">
<link rel="shortcut icon" href="/favicon.ico">
</head><body>
<img src="/tiny.gif" width="1" height="1">
<img src="/hero.jpg" width="640" height="480">
</body></html>"#;
        let hints = parse_html_hints(html);
        assert_eq!(hints.title.as_deref(), Some("Archive & Recall"));
        assert_eq!(
            hints.og_image.as_deref(),
            Some("https://cdn.example.org/og.png")
        );
        assert_eq!(hints.twitter_image.as_deref(), Some("/tw.jpg"));
        assert_eq!(hints.first_large_img.as_deref(), Some("/hero.jpg"));
        assert_eq!(hints.favicon.as_deref(), Some("/favicon.ico"));
        let candidates = resolve_image_candidates(&hints, "http://example.com/page.html");
        assert_eq!(
            candidates,
            vec![
                "https://cdn.example.org/og.png".to_string(),
                "http://example.com/tw.jpg".to_string(),
                "http://example.com/hero.jpg".to_string(),
                "http://example.com/favicon.ico".to_string(),
            ]
        );
    }

    #[test]
    fn falls_back_to_favicon_and_ignores_tiny_images() {
        let html = r#"
        <head><link href="/icon.png" rel="icon"></head>
        <body>
          <img src="/pixel.png" width="1" height="1">
          <img src="data:image/png;base64,AAAA">
        </body>"#;
        let hints = parse_html_hints(html);
        assert!(hints.first_large_img.is_none());
        let candidates = resolve_image_candidates(&hints, "https://example.net/a/");
        assert_eq!(candidates, vec!["https://example.net/icon.png".to_string()]);
    }

    #[test]
    fn html_mime_checks_are_parameter_tolerant() {
        assert!(is_html_mime(Some("text/html; charset=utf-8")));
        assert!(is_html_mime(Some("application/xhtml+xml")));
        assert!(!is_html_mime(Some("text/plain")));
        assert!(!is_html_mime(None));
        assert!(looks_like_html(None, "http://example.com/index.HTML?x=1"));
    }

    #[test]
    fn sniffs_image_magic_over_mislabelled_mime() {
        assert_eq!(
            sniff_image(b"\x89PNG\r\n\x1a\nrest"),
            Some(("image/png", "png"))
        );
        assert!(sniff_image(b"<html>not an image</html>").is_none());
        assert_eq!(
            normalize_image_mime("image/jpeg; charset=binary"),
            Some(("image/jpeg", "jpg"))
        );
    }

    #[test]
    fn repeated_title_tags_stay_linear() {
        let mut html = "<title>".repeat(20_000);
        html.push_str("body");
        let started = Instant::now();
        let hints = parse_html_hints(&html);
        assert!(hints.title.is_none());
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "pathological repeated <title> took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn entity_flood_and_nul_entity() {
        let mut html = String::from("<title>");
        html.push_str(&"&".repeat(50_000));
        html.push_str("</title>");
        let started = Instant::now();
        let hints = parse_html_hints(&html);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "ampersand flood took {:?}",
            started.elapsed()
        );
        assert!(hints.title.is_some());

        assert!(parse_html_hints("<title>&#0;</title>").title.is_none());
        assert_eq!(
            parse_html_hints("<title>a\u{0}b&#1;c</title>")
                .title
                .as_deref(),
            Some("abc")
        );
    }

    #[test]
    fn only_first_256k_is_scanned() {
        let mut html = String::from("<html><head>");
        html.push_str(&" ".repeat(MAX_HINT_BYTES + 1024));
        html.push_str("<title>too late</title><meta property=\"og:image\" content=\"/x.png\">");
        let hints = parse_html_hints(&html);
        assert!(hints.title.is_none());
        assert!(hints.og_image.is_none());
    }

    #[test]
    fn decodes_title_using_page_charset() {
        let mut bytes = b"<html><head><meta charset=\"windows-1252\"><title>Caf".to_vec();
        bytes.push(0xE9);
        bytes.extend_from_slice(b"</title></head></html>");
        let html = decode_html_prefix(&bytes, Some("text/html; charset=windows-1252"));
        assert_eq!(parse_html_hints(&html).title.as_deref(), Some("Café"));
        let html = decode_html_prefix(&bytes, None);
        assert_eq!(parse_html_hints(&html).title.as_deref(), Some("Café"));
        let utf8 = b"<meta charset=\"utf-16\"><title>UTF-8 here</title>";
        let html = decode_html_prefix(utf8, None);
        assert_eq!(parse_html_hints(&html).title.as_deref(), Some("UTF-8 here"));
    }

    #[test]
    fn strips_format_and_bidi_characters_from_titles() {
        let hints = parse_html_hints("<title>Sa\u{202E}fe\u{200B} \u{FEFF}title</title>");
        assert_eq!(hints.title.as_deref(), Some("Safe title"));
    }
}
