//! Wayback replay: payload extraction, URL rewriting and Memento helpers.
//!
//! The rewriting functions are pure and deliberately dependency-free (no HTML
//! parser crate), so the URL table and the CSP-facing behaviour stay testable.
//! Capture payloads arrive in three shapes:
//!
//! * an IA CDX payload blob (body bytes only, MIME on the capture row),
//! * a raw HTTP response stored as a payload blob (head + body), or
//! * a WARC record referenced by `(warc_blob_hash, offset, length)`.
//!
//! All three converge on [`parse_http_response`].

use std::io::Read;

use bytes::Bytes;
use futures::{Stream, StreamExt};
use localwayback_core::repos::blobs;
use localwayback_storage::{ByteRange, StorageRouter};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use url::Url;

use crate::error::{IaError, Result};
use crate::repo::CaptureRecord;

/// Hard ceiling for a WARC container read before a single record is sliced.
const MAX_WARC_CONTAINER_BYTES: u64 = 512 * 1024 * 1024;
/// Bounded room for the `WARC/1.1` header in front of a record block.
const MAX_WARC_HEADER_BYTES: usize = 64 * 1024;
/// Hard ceiling for a decoded response body, before the per-capture cap is
/// applied. Prevents a small gzip bomb from exhausting memory.
const MAX_DECODED_BYTES: u64 = 256 * 1024 * 1024;
/// Flush a started `<style>` block when it grows past this without its close.
const MAX_PENDING_STYLE_BYTES: usize = 2 * 1024 * 1024;

/// Characters that must be escaped when an archived URL is placed in a replay
/// path. `?` and `#` are structural, `%` is escaped so the server's single
/// percent-decode restores existing escapes instead of double-decoding them.
const PATH_ESCAPE: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'<')
    .add(b'>')
    .add(b'`')
    .add(b'?')
    .add(b'#')
    .add(b'%')
    .add(b'{')
    .add(b'}')
    .add(b'\\')
    .add(b'^')
    .add(b'|');

/// A replay payload after the stored HTTP head has been parsed.
#[derive(Debug, Clone, Default)]
pub struct ReplayPayload {
    pub status: u16,
    /// Full original `Content-Type` value, parameters included.
    pub content_type: Option<String>,
    /// Original response headers; callers must pass these through
    /// [`sanitize_headers`].
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub from_warc: bool,
}

/// How a requested timestamp relates to the capture that was resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NearestRelation {
    Exact,
    Before,
    After,
}

impl NearestRelation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Before => "before",
            Self::After => "after",
        }
    }
}

/// Compare two `YYYYMMDDhhmmss` timestamps and report the fallback direction.
pub fn nearest_relation(resolved: &str, requested: &str) -> NearestRelation {
    match resolved.cmp(requested) {
        std::cmp::Ordering::Equal => NearestRelation::Exact,
        std::cmp::Ordering::Less => NearestRelation::Before,
        std::cmp::Ordering::Greater => NearestRelation::After,
    }
}

/// Normalise the `{timestamp}` path segment. Wayback suffix flags (`id_`,
/// `if_`, `im_`, `cs_`) are stripped by the caller; a short digits-only prefix
/// is widened to the start of that year so `/web/1998/...` still resolves.
pub fn normalize_requested_timestamp(input: &str) -> String {
    let digits: String = input.chars().take_while(char::is_ascii_digit).collect();
    if digits.len() == 14 {
        return digits;
    }
    if digits.is_empty() {
        return "99999999999999".to_string();
    }
    let mut out = digits;
    out.push_str("0101000000");
    out.truncate(14);
    out
}

/// Percent-encode an original URL for a single path segment (TimeGate/TimeMap).
pub fn encode_original_url(original_url: &str) -> String {
    utf8_percent_encode(original_url, PATH_ESCAPE).to_string()
}

/// Build a replay path under an explicit path prefix (`/web/` or `/r/{token}/`).
pub fn replay_path_with_prefix(prefix: &str, timestamp_14: &str, original_url: &str) -> String {
    replay_path_with_mode(prefix, timestamp_14, "", original_url)
}

fn replay_path_with_mode(
    prefix: &str,
    timestamp_14: &str,
    mode_suffix: &str,
    original_url: &str,
) -> String {
    format!(
        "{prefix}{timestamp_14}{mode_suffix}/{}",
        utf8_percent_encode(original_url, PATH_ESCAPE)
    )
}

/// Build the replay path for an archived URL. The result is safe to put in an
/// HTML attribute and round-trips through Axum's path decoder.
pub fn replay_path(timestamp_14: &str, original_url: &str) -> String {
    replay_path_with_prefix("/web/", timestamp_14, original_url)
}

/// Build the raw/inner replay path.
pub fn replay_raw_path(timestamp_14: &str, original_url: &str) -> String {
    replay_path_with_mode("/web/", timestamp_14, "id_", original_url)
}

/// Build the inner framed path.
pub fn replay_frame_path(timestamp_14: &str, original_url: &str) -> String {
    replay_path_with_mode("/web/", timestamp_14, "if_", original_url)
}

/// Who captured this row, for the replay banner (§2.4).
pub fn capture_by_line(origin: &str, display_timestamp: &str) -> String {
    let who = match origin {
        "ia_wayback" | "ia_cdx" => "captured by the Internet Archive",
        "crawl" | "live_crawl" => "captured by LocalWayback crawl",
        "warc_import" | "local_warc" => "captured by LocalWayback from an imported WARC",
        _ => "captured by LocalWayback",
    };
    format!("{who} on {display_timestamp} UTC")
}

/// RFC 7231 IMF-fixdate for a 14-digit timestamp.
pub fn http_date(timestamp_14: &str) -> Option<String> {
    if timestamp_14.len() != 14 || !timestamp_14.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let year: i32 = timestamp_14[0..4].parse().ok()?;
    let month: u8 = timestamp_14[4..6].parse().ok()?;
    let day: u8 = timestamp_14[6..8].parse().ok()?;
    let hour: u8 = timestamp_14[8..10].parse().ok()?;
    let minute: u8 = timestamp_14[10..12].parse().ok()?;
    let second: u8 = timestamp_14[12..14].parse().ok()?;
    let date =
        time::Date::from_calendar_date(year, time::Month::try_from(month).ok()?, day).ok()?;
    // Validate the clock components even though the banner shows date only.
    time::Time::from_hms(hour, minute, second).ok()?;
    let weekday = match date.weekday() {
        time::Weekday::Monday => "Mon",
        time::Weekday::Tuesday => "Tue",
        time::Weekday::Wednesday => "Wed",
        time::Weekday::Thursday => "Thu",
        time::Weekday::Friday => "Fri",
        time::Weekday::Saturday => "Sat",
        time::Weekday::Sunday => "Sun",
    };
    let month = match month {
        1 => "Jan",
        2 => "Feb",
        3 => "Mar",
        4 => "Apr",
        5 => "May",
        6 => "Jun",
        7 => "Jul",
        8 => "Aug",
        9 => "Sep",
        10 => "Oct",
        11 => "Nov",
        12 => "Dec",
        _ => return None,
    };
    Some(format!(
        "{weekday}, {day:02} {month} {year:04} {hour:02}:{minute:02}:{second:02} GMT"
    ))
}

fn timestamp_14_of(datetime: time::OffsetDateTime) -> String {
    format!(
        "{:04}{:02}{:02}{:02}{:02}{:02}",
        datetime.year(),
        datetime.month() as u8,
        datetime.day(),
        datetime.hour(),
        datetime.minute(),
        datetime.second()
    )
}

/// Parse an `Accept-Datetime` header. RFC 1123 is the Memento canonical form;
/// RFC 3339 and a bare 14-digit timestamp are accepted as conveniences.
pub fn parse_accept_datetime(value: &str) -> Option<String> {
    let value = value.trim();
    if value.len() == 14 && value.chars().all(|c| c.is_ascii_digit()) {
        return Some(value.to_string());
    }
    let parsed = time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc2822)
        .or_else(|_| {
            time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        })
        .ok()?;
    Some(timestamp_14_of(parsed.to_offset(time::UtcOffset::UTC)))
}

/// Parse a stored HTTP response head. Bytes that do not start with `HTTP/` are
/// treated as a body-only payload (the IA CDX case).
pub fn parse_http_response(bytes: &[u8]) -> ReplayPayload {
    let Some((body_start, head)) = split_http_head(bytes) else {
        return ReplayPayload {
            status: 200,
            content_type: None,
            headers: Vec::new(),
            body: bytes.to_vec(),
            from_warc: false,
        };
    };
    let mut status = 200u16;
    let mut headers: Vec<(String, String)> = Vec::new();
    for (index, line) in head.lines().enumerate() {
        let line = line.trim_end_matches('\r');
        if index == 0 {
            status = line
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .unwrap_or(status);
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    let content_type = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| value.clone());
    let content_encoding = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-encoding"))
        .map(|(_, value)| value.to_ascii_lowercase());
    let mut body = bytes[body_start..].to_vec();
    if let Some(encoding) = content_encoding.as_deref()
        && let Some(decoded) = decode_content_encoding(encoding, &body)
    {
        body = decoded;
    }
    ReplayPayload {
        status,
        content_type,
        headers,
        body,
        from_warc: false,
    }
}

/// Decode the encodings we can guarantee; anything else is left byte-for-byte
/// (the sanitised response never claims an encoding it did not decode).
fn decode_content_encoding(encoding: &str, body: &[u8]) -> Option<Vec<u8>> {
    let encoding = encoding
        .rsplit(',')
        .next()
        .unwrap_or_default()
        .trim()
        .to_string();
    let mut decoded = Vec::new();
    match encoding.as_str() {
        "gzip" | "x-gzip" => {
            flate2::read::MultiGzDecoder::new(body)
                .take(MAX_DECODED_BYTES)
                .read_to_end(&mut decoded)
                .ok()?;
        }
        "deflate" => {
            if flate2::read::ZlibDecoder::new(body)
                .take(MAX_DECODED_BYTES)
                .read_to_end(&mut decoded)
                .is_err()
            {
                decoded.clear();
                flate2::read::DeflateDecoder::new(body)
                    .take(MAX_DECODED_BYTES)
                    .read_to_end(&mut decoded)
                    .ok()?;
            }
        }
        "identity" | "" => return Some(body.to_vec()),
        _ => return None,
    }
    Some(decoded)
}

fn split_http_head(bytes: &[u8]) -> Option<(usize, String)> {
    if !bytes.starts_with(b"HTTP/") {
        return None;
    }
    if let Some(pos) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
        return Some((pos + 4, String::from_utf8_lossy(&bytes[..pos]).to_string()));
    }
    if let Some(pos) = bytes.windows(2).position(|window| window == b"\n\n") {
        return Some((pos + 2, String::from_utf8_lossy(&bytes[..pos]).to_string()));
    }
    Some((bytes.len(), String::from_utf8_lossy(bytes).to_string()))
}

/// Headers that must never be replayed: hop-by-hop, cookies, framing and
/// transport policies that would either poison the browser or leak a live
/// request.
pub fn sanitize_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    const DROP: &[&str] = &[
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "set-cookie",
        "set-cookie2",
        "content-length",
        "content-encoding",
        "content-type",
        "content-disposition",
        "content-security-policy",
        "content-security-policy-report-only",
        "cache-control",
        "expires",
        "x-frame-options",
        "strict-transport-security",
        "public-key-pins",
        "public-key-pins-report-only",
        "alt-svc",
        "clear-site-data",
        "expect-ct",
        "nel",
        "report-to",
        "link",
        "refresh",
        "location",
        "service-worker-allowed",
        "permissions-policy",
        "referrer-policy",
        "clear-site-data",
        "cross-origin-opener-policy",
        "cross-origin-embedder-policy",
        "cross-origin-resource-policy",
    ];
    headers
        .iter()
        .filter(|(name, value)| {
            if name.is_empty() {
                return false;
            }
            let lower = name.to_ascii_lowercase();
            !DROP.iter().any(|drop| lower == *drop)
                && !lower.starts_with("access-control-")
                && !lower.starts_with("cross-origin-")
                && !lower.starts_with("x-archive-")
                && !lower.starts_with("x-lw-")
                && !value.contains('\r')
                && !value.contains('\n')
        })
        .cloned()
        .collect()
}

/// Extract the `charset` parameter from a `Content-Type` header value.
pub fn charset_from_content_type(content_type: &str) -> Option<&str> {
    for param in content_type.split(';').skip(1) {
        let Some((name, value)) = param.split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("charset") {
            let value = value.trim().trim_matches('"').trim_matches('\'');
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    None
}

fn encoding_for_label(label: &str) -> Option<&'static encoding_rs::Encoding> {
    let label = label.trim().trim_matches('"').trim_matches('\'');
    if label.is_empty() {
        return None;
    }
    encoding_rs::Encoding::for_label(label.as_bytes())
}

fn decode_bytes(bytes: &[u8], encoding: &'static encoding_rs::Encoding) -> String {
    encoding.decode(bytes).0.into_owned()
}

/// WHATWG treats a meta-declared `utf-16*` label as UTF-8 (UTF-16 meta tags
/// are only readable if the document was already decoded as ASCII-compatible).
fn meta_encoding_for_label(label: &str) -> Option<&'static encoding_rs::Encoding> {
    let trimmed = label.trim().trim_matches('"').trim_matches('\'');
    if trimmed.to_ascii_lowercase().starts_with("utf-16") {
        return Some(encoding_rs::UTF_8);
    }
    encoding_for_label(trimmed)
}

/// Sniff a charset declaration from the first few KiB of an HTML document:
/// `<meta charset=...>` or `<meta http-equiv="content-type" content="...">`.
fn prescan_html_charset(bytes: &[u8]) -> Option<&'static encoding_rs::Encoding> {
    let window = &bytes[..bytes.len().min(4096)];
    let text = String::from_utf8_lossy(window);
    let lower = text.to_ascii_lowercase();
    let mut search = 0usize;
    while let Some(pos) = lower[search..].find("<meta") {
        let start = search + pos;
        let end = find_tag_end(&text, start).unwrap_or(text.len());
        let tag = &text[start..end];
        if let Some(charset) = extract_attribute(tag, "charset")
            && let Some(encoding) = meta_encoding_for_label(&charset)
        {
            return Some(encoding);
        }
        if let Some(http_equiv) = extract_attribute(tag, "http-equiv")
            && http_equiv.trim().eq_ignore_ascii_case("content-type")
            && let Some(content) = extract_attribute(tag, "content")
            && let Some(charset) = charset_from_content_type(&content)
            && let Some(encoding) = meta_encoding_for_label(charset)
        {
            return Some(encoding);
        }
        search = end.max(start + 5);
        if search >= lower.len() {
            break;
        }
    }
    None
}

/// Decode archived HTML bytes to UTF-8 using BOM, `Content-Type` charset or
/// an in-document `<meta>` declaration, in that order.
pub fn decode_html(bytes: &[u8], content_type: Option<&str>) -> String {
    if let Some((encoding, _)) = encoding_rs::Encoding::for_bom(bytes) {
        return decode_bytes(bytes, encoding);
    }
    if let Some(label) = content_type.and_then(charset_from_content_type)
        && let Some(encoding) = encoding_for_label(label)
    {
        return decode_bytes(bytes, encoding);
    }
    if let Some(encoding) = prescan_html_charset(bytes) {
        return decode_bytes(bytes, encoding);
    }
    decode_bytes(bytes, encoding_rs::UTF_8)
}

/// Decode archived CSS bytes to UTF-8 using BOM, `Content-Type` charset or an
/// initial `@charset` rule.
pub fn decode_css(bytes: &[u8], content_type: Option<&str>) -> String {
    if let Some((encoding, _)) = encoding_rs::Encoding::for_bom(bytes) {
        return decode_bytes(bytes, encoding);
    }
    if let Some(label) = content_type.and_then(charset_from_content_type)
        && let Some(encoding) = encoding_for_label(label)
    {
        return decode_bytes(bytes, encoding);
    }
    let head = &bytes[..bytes.len().min(128)];
    let text = String::from_utf8_lossy(head);
    let trimmed = text.trim_start();
    if trimmed.len() >= 10 && trimmed[..9].eq_ignore_ascii_case("@charset ") {
        if let Some(rest) = trimmed[9..].trim_start().strip_prefix('"')
            && let Some(end) = rest.find('"')
            && let Some(encoding) = encoding_for_label(&rest[..end])
        {
            return decode_bytes(bytes, encoding);
        }
        if let Some(rest) = trimmed[9..].trim_start().strip_prefix('\'')
            && let Some(end) = rest.find('\'')
            && let Some(encoding) = encoding_for_label(&rest[..end])
        {
            return decode_bytes(bytes, encoding);
        }
    }
    decode_bytes(bytes, encoding_rs::UTF_8)
}

/// Rewrite a captured redirect `Location` against the original URL. `mode_suffix`
/// is `""`, `"if_"` or `"id_"`, so the redirect stays in the same replay mode.
pub fn rewrite_redirect_location(
    location: &str,
    base: &Url,
    timestamp_14: &str,
    prefix: &str,
    mode_suffix: &str,
) -> Option<String> {
    let resolved = resolve_redirect_location(location, base)?;
    Some(replay_path_with_mode(
        prefix,
        timestamp_14,
        mode_suffix,
        resolved.as_str(),
    ))
}

fn resolve_redirect_location(location: &str, base: &Url) -> Option<Url> {
    let trimmed = location.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    if let Some((scheme, _)) = trimmed.split_once(':')
        && is_url_scheme(scheme)
    {
        let scheme = scheme.to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return None;
        }
    }
    let resolved = base.join(trimmed).ok()?;
    if !matches!(resolved.scheme(), "http" | "https") {
        return None;
    }
    Some(resolved)
}

/// Lifetime of a replay-origin access token (12 hours).
pub const REPLAY_TOKEN_TTL_SECS: u64 = 12 * 60 * 60;

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let digest = Sha256::digest(key);
        block[..32].copy_from_slice(&digest);
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = [0u8; BLOCK];
    let mut outer_pad = [0u8; BLOCK];
    for i in 0..BLOCK {
        inner_pad[i] = block[i] ^ 0x36;
        outer_pad[i] = block[i] ^ 0x5c;
    }
    let mut inner = Sha256::new();
    inner.update(inner_pad);
    inner.update(data);
    let inner_digest = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(outer_pad);
    outer.update(inner_digest);
    let out = outer.finalize();
    let mut result = [0u8; 32];
    result.copy_from_slice(&out);
    result
}

fn replay_token_message(timestamp_14: &str, archived_origin: &str, expires_at: u64) -> String {
    format!("lw-replay:{timestamp_14}:{archived_origin}:{expires_at:x}")
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right.iter())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

/// Mint a replay-origin token bound to the capture timestamp, archived origin
/// (`scheme://host[:port]`) and a 12-hour expiry.
pub fn mint_replay_token(
    secret: &[u8; 32],
    timestamp_14: &str,
    archived_origin: &str,
    now_secs: u64,
) -> String {
    let expires_at = now_secs.saturating_add(REPLAY_TOKEN_TTL_SECS);
    let signature = hmac_sha256(
        secret,
        replay_token_message(timestamp_14, archived_origin, expires_at).as_bytes(),
    );
    format!("{expires_at:x}-{}", hex::encode(signature))
}

/// Verify a replay-origin token for `timestamp_14` and `archived_origin` at
/// `now_secs`.
pub fn verify_replay_token(
    secret: &[u8; 32],
    token: &str,
    timestamp_14: &str,
    archived_origin: &str,
    now_secs: u64,
) -> bool {
    let Some((expires_hex, signature_hex)) = token.split_once('-') else {
        return false;
    };
    if expires_hex.is_empty()
        || signature_hex.len() != 64
        || archived_origin.is_empty()
        || signature_hex.contains('-')
    {
        return false;
    }
    let Ok(expires_at) = u64::from_str_radix(expires_hex, 16) else {
        return false;
    };
    if expires_at <= now_secs {
        return false;
    }
    let Ok(supplied) = hex::decode(signature_hex) else {
        return false;
    };
    let expected = hmac_sha256(
        secret,
        replay_token_message(timestamp_14, archived_origin, expires_at).as_bytes(),
    );
    constant_time_eq(&supplied, &expected)
}

/// Read one capture's payload from the blob store. WARC references win over a
/// standalone payload blob because the WARC head carries the original status,
/// headers and cookies that the replay path must sanitise.
pub async fn load_payload(
    router: &StorageRouter,
    pool: &sqlx::AnyPool,
    capture: &CaptureRecord,
    max_bytes: u64,
) -> Result<ReplayPayload> {
    if let (Some(blob_hash), Some(offset), Some(length)) = (
        capture.warc_blob_hash.as_deref(),
        capture.warc_offset,
        capture.warc_length,
    ) {
        let blob = blobs::get(pool, blob_hash)
            .await?
            .ok_or_else(|| IaError::NoPayload(capture.id.clone()))?;
        if u64::try_from(blob.size_bytes).unwrap_or(u64::MAX) > MAX_WARC_CONTAINER_BYTES {
            return Err(IaError::PayloadTooLarge(capture.id.clone()));
        }
        let mut reader = router.get(blob_hash, None).await?;
        let mut container = Vec::new();
        reader.read_to_end(&mut container).await?;
        let record = extract_warc_record(&container, offset as u64, length as u64)?;
        let mut payload = parse_http_response(&record);
        payload.from_warc = true;
        if payload.body.len() as u64 > max_bytes {
            return Err(IaError::PayloadTooLarge(capture.id.clone()));
        }
        return Ok(payload);
    }

    let Some(blob_hash) = capture.payload_blob_hash.as_deref() else {
        return Err(IaError::NoPayload(capture.id.clone()));
    };
    let blob = blobs::get(pool, blob_hash)
        .await?
        .ok_or_else(|| IaError::NoPayload(capture.id.clone()))?;
    if u64::try_from(blob.size_bytes).unwrap_or(u64::MAX) > max_bytes {
        return Err(IaError::PayloadTooLarge(capture.id.clone()));
    }
    let mut reader = router.get(blob_hash, None).await?;
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await?;
    if bytes.len() as u64 > max_bytes {
        return Err(IaError::PayloadTooLarge(capture.id.clone()));
    }
    let payload = parse_http_response(&bytes);
    if payload.body.len() as u64 > max_bytes {
        return Err(IaError::PayloadTooLarge(capture.id.clone()));
    }
    Ok(payload)
}

/// Multi-capture payload loader that caches whole WARC containers per blob
/// hash and ranges plain WARC records directly where the offset allows. One
/// thumbnail job may inspect an HTML page and several image candidates in the
/// same WARC; this avoids re-reading the container for each candidate.
pub struct PayloadLoader<'a> {
    router: &'a StorageRouter,
    pool: &'a sqlx::AnyPool,
    max_bytes: u64,
    containers: Option<(String, Vec<u8>)>,
}

impl<'a> PayloadLoader<'a> {
    pub fn new(router: &'a StorageRouter, pool: &'a sqlx::AnyPool, max_bytes: u64) -> Self {
        Self {
            router,
            pool,
            max_bytes,
            containers: None,
        }
    }

    pub async fn load(&mut self, capture: &CaptureRecord) -> Result<ReplayPayload> {
        if let (Some(blob_hash), Some(offset), Some(length)) = (
            capture.warc_blob_hash.as_deref(),
            capture.warc_offset,
            capture.warc_length,
        ) {
            let length_u64 = u64::try_from(length).unwrap_or(u64::MAX);
            if length_u64 > self.max_bytes.saturating_add(MAX_WARC_HEADER_BYTES as u64) {
                return Err(IaError::PayloadTooLarge(capture.id.clone()));
            }
            let blob = blobs::get(self.pool, blob_hash)
                .await?
                .ok_or_else(|| IaError::NoPayload(capture.id.clone()))?;
            let size = u64::try_from(blob.size_bytes).unwrap_or(u64::MAX);
            if size > MAX_WARC_CONTAINER_BYTES {
                return Err(IaError::PayloadTooLarge(capture.id.clone()));
            }
            if offset >= 0 {
                let start = offset as u64;
                let end = start
                    .saturating_add(length_u64)
                    .saturating_add(MAX_WARC_HEADER_BYTES as u64)
                    .min(size);
                if let Ok(range) = ByteRange::new(start, end)
                    && let Ok(mut reader) = self.router.get(blob_hash, Some(range)).await
                {
                    let mut window = Vec::new();
                    if reader.read_to_end(&mut window).await.is_ok()
                        && (window.starts_with(b"WARC/") || window.starts_with(b"HTTP/"))
                        && let Ok(record) = extract_warc_record(&window, 0, length_u64)
                    {
                        let mut payload = parse_http_response(&record);
                        payload.from_warc = true;
                        if payload.body.len() as u64 > self.max_bytes {
                            return Err(IaError::PayloadTooLarge(capture.id.clone()));
                        }
                        return Ok(payload);
                    }
                }
            }
            if self
                .containers
                .as_ref()
                .is_none_or(|(cached, _)| cached != blob_hash)
            {
                let mut reader = self.router.get(blob_hash, None).await?;
                let mut container = Vec::new();
                reader.read_to_end(&mut container).await?;
                self.containers = Some((blob_hash.to_string(), container));
            }
            let container = self
                .containers
                .as_ref()
                .map(|(_, bytes)| bytes)
                .ok_or_else(|| IaError::NoPayload(capture.id.clone()))?;
            let record = extract_warc_record(container, offset as u64, length_u64)?;
            let mut payload = parse_http_response(&record);
            payload.from_warc = true;
            if payload.body.len() as u64 > self.max_bytes {
                return Err(IaError::PayloadTooLarge(capture.id.clone()));
            }
            return Ok(payload);
        }

        let Some(blob_hash) = capture.payload_blob_hash.as_deref() else {
            return Err(IaError::NoPayload(capture.id.clone()));
        };
        let blob = blobs::get(self.pool, blob_hash)
            .await?
            .ok_or_else(|| IaError::NoPayload(capture.id.clone()))?;
        if u64::try_from(blob.size_bytes).unwrap_or(u64::MAX) > self.max_bytes {
            return Err(IaError::PayloadTooLarge(capture.id.clone()));
        }
        let mut reader = self.router.get(blob_hash, None).await?;
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await?;
        if bytes.len() as u64 > self.max_bytes {
            return Err(IaError::PayloadTooLarge(capture.id.clone()));
        }
        let payload = parse_http_response(&bytes);
        if payload.body.len() as u64 > self.max_bytes {
            return Err(IaError::PayloadTooLarge(capture.id.clone()));
        }
        Ok(payload)
    }
}

/// Read the HTTP block of a WARC record. `offset` points at the `WARC/1.1`
/// line (the value both the IA importer and the crawler store) and `length` is
/// the record's `Content-Length`. The WARC header is skipped here, so replay
/// parses the original HTTP response rather than the WARC envelope.
fn extract_warc_record(bytes: &[u8], offset: u64, length: u64) -> Result<Vec<u8>> {
    let length = usize::try_from(length)
        .map_err(|_| IaError::Warc("record length does not fit this platform".to_string()))?;
    let window_len = length.saturating_add(MAX_WARC_HEADER_BYTES);
    let window: Vec<u8> = if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut decoder = flate2::read::MultiGzDecoder::new(bytes);
        let mut sink = std::io::sink();
        std::io::copy(&mut decoder.by_ref().take(offset), &mut sink)?;
        let mut window = Vec::new();
        decoder.take(window_len as u64).read_to_end(&mut window)?;
        window
    } else {
        let offset = usize::try_from(offset)
            .map_err(|_| IaError::Warc("record offset does not fit this platform".to_string()))?;
        let end = offset.saturating_add(window_len).min(bytes.len());
        bytes
            .get(offset..end)
            .map(std::borrow::ToOwned::to_owned)
            .ok_or_else(|| IaError::Warc("record lies outside the container".to_string()))?
    };

    // Compatibility for rows written before offsets were moved to the block
    // start: if this is not a WARC header, treat the window as the block.
    let block_start = if window.starts_with(b"WARC/") {
        window
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|position| position + 4)
            .ok_or_else(|| IaError::Warc("WARC header has no terminator".to_string()))?
    } else {
        0
    };
    let end = block_start.saturating_add(length);
    window
        .get(block_start..end)
        .map(std::borrow::ToOwned::to_owned)
        .ok_or_else(|| {
            IaError::Warc(format!(
                "truncated WARC record: wanted {length} block bytes, got {}",
                window.len().saturating_sub(block_start)
            ))
        })
}

// ------------------------------------------------------------------ rewriting

/// A URL scheme starts with a letter and contains only scheme characters.
fn is_url_scheme(value: &str) -> bool {
    let mut chars = value.chars();
    chars.next().is_some_and(|ch| ch.is_ascii_alphabetic())
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
}

/// Per-request token issuer for replay-origin URLs. The rewriter mints a
/// distinct token for each target archived origin so nested cross-host
/// resources carry a token bound to their own origin.
#[derive(Debug, Clone)]
pub struct ReplayTokenIssuer {
    pub secret: [u8; 32],
    pub now_secs: u64,
}

struct UrlRewrite<'a> {
    timestamp: &'a str,
    prefix: &'a str,
    token: Option<&'a ReplayTokenIssuer>,
}

impl UrlRewrite<'_> {
    fn replay_url(&self, resolved: &Url, mode_suffix: &str) -> String {
        if let Some(token_cfg) = self.token {
            let origin = resolved.origin().ascii_serialization();
            let token = mint_replay_token(
                &token_cfg.secret,
                self.timestamp,
                &origin,
                token_cfg.now_secs,
            );
            format!(
                "/r/{token}/{}{mode_suffix}/{}",
                self.timestamp,
                utf8_percent_encode(resolved.as_str(), PATH_ESCAPE)
            )
        } else {
            replay_path_with_mode(self.prefix, self.timestamp, mode_suffix, resolved.as_str())
        }
    }

    fn is_rewritten_path(&self, value: &str) -> bool {
        if self.token.is_some() {
            let Some(rest) = value.strip_prefix("/r/") else {
                return false;
            };
            let Some((token, rest)) = rest.split_once('/') else {
                return false;
            };
            !token.is_empty() && is_timestamp_replay_suffix(rest)
        } else {
            let Some(rest) = value.strip_prefix(self.prefix) else {
                return false;
            };
            is_timestamp_replay_suffix(rest)
        }
    }

    fn rewrite_url(&self, raw: &str, base: &Url) -> Option<String> {
        let trimmed = raw.trim();
        // Reserved runtime path injected by the replay-origin shim; never
        // rewrite it into an archived URL.
        if trimmed == "/__lw/replay.js" {
            return None;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') || self.is_rewritten_path(trimmed) {
            return None;
        }
        if let Some((scheme, _)) = trimmed.split_once(':')
            && is_url_scheme(scheme)
        {
            let scheme = scheme.to_ascii_lowercase();
            if scheme != "http" && scheme != "https" {
                // mailto:, tel:, data:, javascript:, blob:, about:, magnet:, …
                return None;
            }
        }
        let resolved = base.join(trimmed).ok()?;
        if !matches!(resolved.scheme(), "http" | "https") {
            return None;
        }
        Some(self.replay_url(&resolved, ""))
    }

    fn rewrite_srcset(&self, value: &str, base: &Url) -> String {
        let mut out = Vec::new();
        for candidate in value.split(',') {
            let candidate = candidate.trim();
            if candidate.is_empty() {
                continue;
            }
            let split = candidate
                .find(char::is_whitespace)
                .unwrap_or(candidate.len());
            let (url, descriptor) = candidate.split_at(split);
            let descriptor = descriptor.trim();
            let rewritten = self
                .rewrite_url(url, base)
                .unwrap_or_else(|| url.to_string());
            if descriptor.is_empty() {
                out.push(rewritten);
            } else {
                out.push(format!("{rewritten} {descriptor}"));
            }
        }
        out.join(", ")
    }

    fn rewrite_css(&self, css: &str, base: &Url) -> String {
        let bytes = css.as_bytes();
        let mut out = String::with_capacity(css.len());
        let mut i = 0usize;
        let mut copy_from = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                i = find_bytes(bytes, i + 2, b"*/").map_or(bytes.len(), |pos| pos + 2);
                continue;
            }
            if bytes[i] == b'"' || bytes[i] == b'\'' {
                i = skip_css_string(bytes, i);
                continue;
            }
            if starts_ident(bytes, i, b"url(")
                && let Some((url, after)) = parse_css_url(css, i + 4)
            {
                let rewritten = self.rewrite_url(&url, base).unwrap_or(url);
                out.push_str(&css[copy_from..i]);
                push_css_url(&mut out, &rewritten);
                i = after;
                copy_from = after;
                continue;
            }
            let image_set_len = if starts_ident(bytes, i, b"-webkit-image-set(") {
                Some(18usize)
            } else if starts_ident(bytes, i, b"image-set(") {
                Some(10usize)
            } else {
                None
            };
            if let Some(len) = image_set_len {
                if let Some((rewritten, after)) = self.rewrite_image_set(css, i + len, base) {
                    out.push_str(&css[copy_from..i + len]);
                    out.push_str(&rewritten);
                    i = after;
                    copy_from = after;
                    continue;
                }
                i += len;
                continue;
            }
            if starts_ident(bytes, i, b"@import") {
                let mut j = i + 7;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                    out.push_str(&css[copy_from..i]);
                    if let Some((value, after)) = parse_css_string(css, j) {
                        let rewritten = self.rewrite_url(&value, base).unwrap_or(value);
                        out.push_str("@import ");
                        push_css_url(&mut out, &rewritten);
                        i = after;
                        copy_from = after;
                        continue;
                    }
                }
                i = j;
                continue;
            }
            i += 1;
        }
        out.push_str(&css[copy_from..]);
        out
    }

    /// Rewrite string and `url(...)` candidates inside `image-set(...)`. `at`
    /// points just after the opening parenthesis; the returned string includes
    /// the closing parenthesis. Scans at most 4 KiB per call.
    fn rewrite_image_set(&self, css: &str, at: usize, base: &Url) -> Option<(String, usize)> {
        let bytes = css.as_bytes();
        let mut out = String::new();
        let mut segment_start = at;
        let mut i = at;
        let mut depth = 1usize;
        let scan_end = bytes.len().min(at.saturating_add(4096));
        while i < scan_end {
            if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                i = find_bytes(bytes, i + 2, b"*/").map_or(bytes.len(), |pos| pos + 2);
                continue;
            }
            if bytes[i] == b'"' || bytes[i] == b'\'' {
                if let Some((value, after)) = parse_css_string(css, i) {
                    let rewritten = self.rewrite_url(&value, base).unwrap_or(value);
                    out.push_str(&css[segment_start..i]);
                    push_css_string(&mut out, &rewritten);
                    i = after;
                    segment_start = after;
                    continue;
                }
                return None;
            }
            if starts_ident(bytes, i, b"url(")
                && let Some((url, after)) = parse_css_url(css, i + 4)
            {
                let rewritten = self.rewrite_url(&url, base).unwrap_or(url);
                out.push_str(&css[segment_start..i]);
                push_css_url(&mut out, &rewritten);
                i = after;
                segment_start = after;
                continue;
            }
            match bytes[i] {
                b'(' => {
                    depth += 1;
                    i += 1;
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        out.push_str(&css[segment_start..=i]);
                        return Some((out, i + 1));
                    }
                    i += 1;
                }
                _ => {
                    i += utf8_char_len(bytes, i);
                }
            }
        }
        None
    }
}

fn is_timestamp_replay_suffix(rest: &str) -> bool {
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits != 14 {
        return false;
    }
    let after = &rest[14..];
    after.starts_with('/')
        || after.starts_with("id_/")
        || after.starts_with("if_/")
        || after.starts_with("im_/")
        || after.starts_with("cs_/")
}

fn prefix_context<'a>(timestamp_14: &'a str, prefix: &'a str) -> UrlRewrite<'a> {
    UrlRewrite {
        timestamp: timestamp_14,
        prefix,
        token: None,
    }
}

/// Rewrite one URL to `{prefix}{ts}/{absolute}`.
pub fn rewrite_url_with_prefix(
    raw: &str,
    base: &Url,
    timestamp_14: &str,
    prefix: &str,
) -> Option<String> {
    prefix_context(timestamp_14, prefix).rewrite_url(raw, base)
}

/// Rewrite one URL to `/web/{ts}/{absolute}`.
pub fn rewrite_url(raw: &str, base: &Url, timestamp_14: &str) -> Option<String> {
    rewrite_url_with_prefix(raw, base, timestamp_14, "/web/")
}

/// Rewrite a `srcset` list, keeping each width/density descriptor.
pub fn rewrite_srcset_with_prefix(
    value: &str,
    base: &Url,
    timestamp_14: &str,
    prefix: &str,
) -> String {
    prefix_context(timestamp_14, prefix).rewrite_srcset(value, base)
}

/// Rewrite a `srcset` list with the default `/web/` prefix.
pub fn rewrite_srcset(value: &str, base: &Url, timestamp_14: &str) -> String {
    rewrite_srcset_with_prefix(value, base, timestamp_14, "/web/")
}

/// Rewrite `url(...)`, `image-set(...)`, `@import url(...)` and `@import "..."`
/// in CSS under `prefix`.
pub fn rewrite_css_with_prefix(css: &str, base: &Url, timestamp_14: &str, prefix: &str) -> String {
    prefix_context(timestamp_14, prefix).rewrite_css(css, base)
}

/// Rewrite CSS with the default `/web/` prefix.
pub fn rewrite_css(css: &str, base: &Url, timestamp_14: &str) -> String {
    rewrite_css_with_prefix(css, base, timestamp_14, "/web/")
}

fn utf8_char_len(bytes: &[u8], at: usize) -> usize {
    let byte = bytes[at];
    if byte < 0x80 {
        1
    } else if byte >> 5 == 0b110 {
        2
    } else if byte >> 4 == 0b1110 {
        3
    } else if byte >> 3 == 0b11110 {
        4
    } else {
        1
    }
}

fn push_css_string(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' | '\r' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out.push('"');
}

fn starts_ident(bytes: &[u8], at: usize, ident: &[u8]) -> bool {
    if !bytes[at..].starts_with(ident) {
        return false;
    }
    if at > 0 {
        let prev = bytes[at - 1];
        if prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'-' || prev == b'\\' {
            return false;
        }
    }
    true
}

fn find_bytes(haystack: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if from > haystack.len() || needle.is_empty() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|pos| pos + from)
}

fn find_bytes_ci(haystack: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if from > haystack.len() || needle.is_empty() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
        .map(|pos| pos + from)
}

fn skip_css_string(bytes: &[u8], at: usize) -> usize {
    let quote = bytes[at];
    let mut i = at + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn parse_css_string(css: &str, at: usize) -> Option<(String, usize)> {
    let bytes = css.as_bytes();
    let quote = *bytes.get(at)?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let mut i = at + 1;
    let mut raw = String::new();
    let start = i;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            raw.push_str(&css[start..i]);
            return Some((css_unescape(&raw), i + 1));
        }
        i += 1;
    }
    None
}

fn parse_css_url(css: &str, at: usize) -> Option<(String, usize)> {
    let bytes = css.as_bytes();
    let mut i = at;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    if bytes[i] == b'"' || bytes[i] == b'\'' {
        let (value, after) = parse_css_string(css, i)?;
        let mut j = after;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if bytes.get(j) != Some(&b')') {
            return None;
        }
        return Some((value, j + 1));
    }
    let start = i;
    while i < bytes.len() && bytes[i] != b')' {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        i += 1;
    }
    if bytes.get(i) != Some(&b')') {
        return None;
    }
    Some((css_unescape(css[start..i].trim()), i + 1))
}

fn push_css_url(out: &mut String, url: &str) {
    out.push_str("url(\"");
    for ch in url.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' | '\r' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out.push_str("\")");
}

/// Resolve CSS backslash escapes (hex and single-character forms).
fn css_unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let Some(next) = chars.peek().copied() else {
            break;
        };
        if next.is_ascii_hexdigit() {
            let mut hex = String::new();
            while let Some(candidate) = chars.peek().copied() {
                if candidate.is_ascii_hexdigit() && hex.len() < 6 {
                    hex.push(candidate);
                    chars.next();
                } else {
                    break;
                }
            }
            if chars.peek().is_some_and(|c| c.is_ascii_whitespace()) {
                chars.next();
            }
            if let Some(decoded) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                out.push(decoded);
            }
        } else {
            chars.next();
            out.push(next);
        }
    }
    out
}

/// Options for HTML/CSS URL rewriting: timestamp, replay path prefix, optional
/// per-origin token issuer and an optional runtime shim injected first in `<head>`.
#[derive(Debug, Clone)]
pub struct RewriteConfig {
    pub timestamp: String,
    pub prefix: String,
    pub token: Option<ReplayTokenIssuer>,
    pub shim: Option<ReplayShim>,
}

/// Inline `window.__LW` configuration for the replay-origin shim.
#[derive(Debug, Clone)]
pub struct ReplayShim {
    pub timestamp: String,
    pub prefix: String,
    pub origin: String,
}

impl RewriteConfig {
    pub fn standard(timestamp_14: &str) -> Self {
        Self::with_prefix(timestamp_14, "/web/")
    }

    pub fn with_prefix(timestamp_14: &str, prefix: &str) -> Self {
        Self {
            timestamp: timestamp_14.to_string(),
            prefix: prefix.to_string(),
            token: None,
            shim: None,
        }
    }

    /// Token mode: each rewritten URL mints a token for its own archived
    /// origin; `shim_prefix` is the token-prefixed path for the top-level page.
    pub fn with_token(
        timestamp_14: &str,
        secret: [u8; 32],
        now_secs: u64,
        shim_prefix: &str,
    ) -> Self {
        Self {
            timestamp: timestamp_14.to_string(),
            prefix: shim_prefix.to_string(),
            token: Some(ReplayTokenIssuer { secret, now_secs }),
            shim: None,
        }
    }

    fn context(&self) -> UrlRewrite<'_> {
        UrlRewrite {
            timestamp: &self.timestamp,
            prefix: &self.prefix,
            token: self.token.as_ref(),
        }
    }

    pub fn with_shim(mut self, origin: &str) -> Self {
        self.shim = Some(ReplayShim {
            timestamp: self.timestamp.clone(),
            prefix: self.prefix.clone(),
            origin: origin.to_string(),
        });
        self
    }
}

/// Rewrite CSS using a full [`RewriteConfig`] (including token minting).
pub fn rewrite_css_with_config(css: &str, base: &Url, config: &RewriteConfig) -> String {
    config.context().rewrite_css(css, base)
}

/// Rewrite a captured redirect `Location` using a full [`RewriteConfig`].
pub fn rewrite_redirect_location_with_config(
    location: &str,
    base: &Url,
    config: &RewriteConfig,
    mode_suffix: &str,
) -> Option<String> {
    let resolved = resolve_redirect_location(location, base)?;
    Some(config.context().replay_url(&resolved, mode_suffix))
}

/// Rewrite one URL using a full [`RewriteConfig`].
pub fn rewrite_url_with_config(raw: &str, base: &Url, config: &RewriteConfig) -> Option<String> {
    config.context().rewrite_url(raw, base)
}

/// Rewrite an HTML document in one pass. Callers that have a size cap should use
/// [`rewrite_html_stream`] instead.
pub fn rewrite_html(html: &str, page_url: &Url, timestamp_14: &str) -> String {
    rewrite_html_with_config(html, page_url, &RewriteConfig::standard(timestamp_14))
}

fn render_shim_html(shim: &ReplayShim) -> String {
    let value = serde_json::json!({
        "ts": shim.timestamp,
        "prefix": shim.prefix,
        "origin": shim.origin,
    });
    format!("<script>window.__LW={value};</script><script src=\"/__lw/replay.js\"></script>")
}

fn find_head_open_end(html: &str) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut from = 0usize;
    while let Some(pos) = find_bytes_ci(bytes, from, b"<head") {
        let after = pos + 5;
        let boundary = bytes.get(after).copied();
        if matches!(
            boundary,
            Some(byte) if byte.is_ascii_whitespace() || byte == b'>' || byte == b'/'
        ) && let Some(end) = find_tag_end(html, pos)
        {
            return Some(end);
        }
        from = pos + 1;
    }
    None
}

fn root_insert_offset(html: &str) -> usize {
    let bytes = html.as_bytes();
    let mut pos = 0usize;
    if html.starts_with('\u{feff}') {
        pos += 3;
    }
    loop {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if html[pos..].starts_with("<!--") {
            match find_bytes(bytes, pos + 4, b"-->") {
                Some(end) => {
                    pos = end + 3;
                    continue;
                }
                None => return pos,
            }
        }
        break;
    }
    if html[pos..].len() >= 9
        && html[pos..pos + 9].eq_ignore_ascii_case("<!doctype")
        && let Some(end) = find_tag_end(html, pos)
    {
        pos = end;
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
    }
    if html[pos..].len() >= 5
        && html[pos..pos + 5].eq_ignore_ascii_case("<html")
        && let Some(end) = find_tag_end(html, pos)
    {
        pos = end;
    }
    pos
}

fn inject_shim_into_html(html: &str, shim_html: &str) -> String {
    if let Some(end) = find_head_open_end(html) {
        let mut out = String::with_capacity(html.len() + shim_html.len());
        out.push_str(&html[..end]);
        out.push_str(shim_html);
        out.push_str(&html[end..]);
        return out;
    }
    let at = root_insert_offset(html);
    let synthesized = format!("<head>{shim_html}</head>");
    let mut out = String::with_capacity(html.len() + synthesized.len());
    out.push_str(&html[..at]);
    out.push_str(&synthesized);
    out.push_str(&html[at..]);
    out
}

/// Rewrite an HTML document with an explicit prefix and optional shim.
pub fn rewrite_html_with_config(html: &str, page_url: &Url, config: &RewriteConfig) -> String {
    let (html_owned, effective_config) = if let Some(shim) = &config.shim {
        let injected = inject_shim_into_html(html, &render_shim_html(shim));
        let mut cfg = config.clone();
        cfg.shim = None;
        (injected, cfg)
    } else {
        (html.to_string(), config.clone())
    };
    let base = effective_base(html_owned.as_bytes(), page_url);
    let mut rewriter = HtmlRewriter::new(base, effective_config);
    let mut out = rewriter.feed(&html_owned);
    out.push_str(&rewriter.finish());
    out
}

/// Stream a rewritten HTML body. Used when the document is above
/// `wayback.max_rewrite_bytes`: the `<base href>` scan still runs, but output is
/// produced in bounded chunks.
pub fn rewrite_html_stream(
    body: Vec<u8>,
    page_url: Url,
    timestamp_14: String,
    chunk_size: usize,
) -> impl Stream<Item = std::io::Result<Bytes>> {
    let config = RewriteConfig::standard(&timestamp_14);
    rewrite_html_stream_with_config(body, page_url, config, chunk_size)
}

/// Stream a rewritten HTML body with an explicit prefix and optional shim.
pub fn rewrite_html_stream_with_config(
    mut body: Vec<u8>,
    page_url: Url,
    config: RewriteConfig,
    chunk_size: usize,
) -> impl Stream<Item = std::io::Result<Bytes>> {
    let config = if let Some(shim) = &config.shim {
        let html = String::from_utf8_lossy(&body).into_owned();
        body = inject_shim_into_html(&html, &render_shim_html(shim)).into_bytes();
        let mut cfg = config;
        cfg.shim = None;
        cfg
    } else {
        config
    };
    let base = effective_base(&body, &page_url);
    let state = StreamState {
        body,
        offset: 0,
        carry: Vec::new(),
        rewriter: HtmlRewriter::new(base, config),
        chunk: chunk_size.max(1024),
        finished: false,
    };
    futures::stream::unfold(state, |mut state| async move {
        loop {
            if state.offset >= state.body.len() {
                if !state.carry.is_empty() {
                    let text = String::from_utf8_lossy(&state.carry).to_string();
                    state.carry.clear();
                    let out = state.rewriter.feed(&text);
                    if !out.is_empty() {
                        return Some((Ok(Bytes::from(out)), state));
                    }
                }
                if state.finished {
                    return None;
                }
                state.finished = true;
                let tail = state.rewriter.finish();
                if tail.is_empty() {
                    return None;
                }
                return Some((Ok(Bytes::from(tail)), state));
            }
            let end = (state.offset + state.chunk).min(state.body.len());
            let mut combined = std::mem::take(&mut state.carry);
            combined.extend_from_slice(&state.body[state.offset..end]);
            state.offset = end;
            let valid = match std::str::from_utf8(&combined) {
                Ok(_) => combined.len(),
                Err(err) if err.valid_up_to() > 0 => err.valid_up_to(),
                Err(_) => combined.len(),
            };
            let text = String::from_utf8_lossy(&combined[..valid]).to_string();
            state.carry = combined[valid..].to_vec();
            let out = state.rewriter.feed(&text);
            if !out.is_empty() {
                return Some((Ok(Bytes::from(out)), state));
            }
        }
    })
}

struct StreamState {
    body: Vec<u8>,
    offset: usize,
    carry: Vec<u8>,
    rewriter: HtmlRewriter,
    chunk: usize,
    finished: bool,
}

/// First `<base href>` in the document, resolved against the page URL.
pub fn effective_base(body: &[u8], page_url: &Url) -> Url {
    let mut search_from = 0usize;
    while let Some(pos) = find_bytes_ci(body, search_from, b"<base") {
        let boundary = pos + 5;
        if boundary < body.len()
            && !(body[boundary].is_ascii_whitespace()
                || body[boundary] == b'>'
                || body[boundary] == b'/')
        {
            search_from = boundary;
            continue;
        }
        let tail = String::from_utf8_lossy(&body[pos..]);
        let Some(end) = find_tag_end(&tail, 0).map(|end| pos + end) else {
            break;
        };
        let tag = String::from_utf8_lossy(&body[pos..end]);
        if let Some(href) = extract_attribute(&tag, "href")
            && let Ok(resolved) = page_url.join(&html_unescape(&href))
            && matches!(resolved.scheme(), "http" | "https")
        {
            return resolved;
        }
        search_from = end;
    }
    page_url.clone()
}

fn extract_attribute(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut search = 0usize;
    while let Some(pos) = lower[search..].find(name) {
        let start = search + pos;
        let before_ok = start == 0
            || lower.as_bytes()[start - 1].is_ascii_whitespace()
            || lower.as_bytes()[start - 1] == b'<';
        let after = start + name.len();
        if !before_ok || lower.as_bytes().get(after) != Some(&b'=') {
            search = after;
            continue;
        }
        let mut value_start = after + 1;
        while value_start < lower.len() && lower.as_bytes()[value_start].is_ascii_whitespace() {
            value_start += 1;
        }
        if value_start >= tag.len() {
            return None;
        }
        let quote = tag.as_bytes()[value_start];
        if quote == b'"' || quote == b'\'' {
            let rest = &tag[value_start + 1..];
            let end = rest.find(quote as char)?;
            return Some(rest[..end].to_string());
        }
        let rest = &tag[value_start..];
        let end = rest
            .find(|c: char| c.is_ascii_whitespace() || c == '>')
            .unwrap_or(rest.len());
        return Some(rest[..end].to_string());
    }
    None
}

struct HtmlRewriter {
    base: Url,
    config: RewriteConfig,
    pending: String,
    script: bool,
    style: bool,
    comment: bool,
}

impl HtmlRewriter {
    fn new(base: Url, config: RewriteConfig) -> Self {
        Self {
            base,
            config,
            pending: String::new(),
            script: false,
            style: false,
            comment: false,
        }
    }

    fn feed(&mut self, chunk: &str) -> String {
        self.pending.push_str(chunk);
        self.drain(false)
    }

    fn finish(&mut self) -> String {
        self.drain(true)
    }

    fn drain(&mut self, final_chunk: bool) -> String {
        let mut out = String::new();
        loop {
            if self.comment {
                if let Some(pos) = self.pending.find("-->") {
                    out.push_str(&self.pending[..pos + 3]);
                    self.pending.drain(..pos + 3);
                    self.comment = false;
                } else if final_chunk {
                    out.push_str(&self.pending);
                    self.pending.clear();
                }
                break;
            }
            if self.script {
                if let Some(pos) = self.pending.to_ascii_lowercase().find("</script") {
                    let end = find_tag_end(&self.pending, pos).unwrap_or(self.pending.len());
                    out.push_str(&self.pending[..end]);
                    self.pending.drain(..end);
                    self.script = false;
                    continue;
                } else if final_chunk {
                    out.push_str(&self.pending);
                    self.pending.clear();
                }
                break;
            }
            if self.style {
                if let Some(pos) = self.pending.to_ascii_lowercase().find("</style") {
                    let content = self.pending[..pos].to_string();
                    out.push_str(&self.config.context().rewrite_css(&content, &self.base));
                    let end = find_tag_end(&self.pending, pos).unwrap_or(self.pending.len());
                    out.push_str(&self.pending[pos..end]);
                    self.pending.drain(..end);
                    self.style = false;
                    continue;
                }
                if final_chunk || self.pending.len() > MAX_PENDING_STYLE_BYTES {
                    let content = std::mem::take(&mut self.pending);
                    out.push_str(&self.config.context().rewrite_css(&content, &self.base));
                    break;
                }
                break;
            }

            let Some(pos) = self.pending.find('<') else {
                out.push_str(&self.pending);
                self.pending.clear();
                break;
            };
            if pos > 0 {
                out.push_str(&self.pending[..pos]);
                self.pending.drain(..pos);
            }
            if self.pending.len() < 2 {
                if final_chunk {
                    out.push_str(&self.pending);
                    self.pending.clear();
                }
                break;
            }
            if self.pending.starts_with("<!--") {
                self.pending.drain(..4);
                self.comment = true;
                continue;
            }
            if self.pending.starts_with("<!") || self.pending.starts_with("<?") {
                let Some(end) = find_tag_end(&self.pending, 0) else {
                    if final_chunk {
                        out.push_str(&self.pending);
                        self.pending.clear();
                    }
                    break;
                };
                out.push_str(&self.pending[..end]);
                self.pending.drain(..end);
                continue;
            }
            let Some(end) = find_tag_end(&self.pending, 0) else {
                if final_chunk {
                    out.push_str(&self.pending);
                    self.pending.clear();
                }
                break;
            };
            let tag = self.pending[..end].to_string();
            self.pending.drain(..end);
            if tag.starts_with("</") {
                out.push_str(&tag);
                continue;
            }
            let name = tag_name(&tag);
            if name == "script" {
                // Rewrite the opening tag (external `src` included) before
                // switching to raw script-body mode. Previously `<script
                // src="/app.js">` kept its root-relative URL and requested
                // LocalWayback's own `/app.js`.
                out.push_str(&self.rewrite_tag(&tag, &name));
                self.script = true;
            } else if name == "style" {
                out.push_str(&tag);
                self.style = true;
            } else {
                out.push_str(&self.rewrite_tag(&tag, &name));
            }
        }
        out
    }

    fn rewrite_tag(&self, tag: &str, tag_name: &str) -> String {
        let meta_image = tag_name == "meta" && meta_is_image(tag);
        let bytes = tag.as_bytes();
        let mut out = String::with_capacity(tag.len() + 32);
        out.push('<');
        let mut i = 1usize;
        if bytes.get(i) == Some(&b'/') {
            out.push('/');
            i += 1;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        out.push_str(&tag[name_start..i]);

        while i < bytes.len() {
            let space_start = i;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            out.push_str(&tag[space_start..i]);
            if i >= bytes.len() {
                break;
            }
            if bytes[i] == b'>' {
                out.push_str(&tag[i..]);
                break;
            }
            if bytes[i] == b'/' {
                out.push_str(&tag[i..]);
                break;
            }
            let attr_start = i;
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && bytes[i] != b'='
                && bytes[i] != b'>'
                && bytes[i] != b'/'
            {
                i += 1;
            }
            let attr = &tag[attr_start..i];
            out.push_str(attr);
            let ws_start = i;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            out.push_str(&tag[ws_start..i]);
            if bytes.get(i) != Some(&b'=') {
                continue;
            }
            out.push('=');
            i += 1;
            let ws_start = i;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            out.push_str(&tag[ws_start..i]);
            if i >= bytes.len() {
                break;
            }
            let quote = bytes[i];
            let (value, next, quote) = if quote == b'"' || quote == b'\'' {
                let start = i + 1;
                let mut j = start;
                while j < bytes.len() && bytes[j] != quote {
                    j += 1;
                }
                (
                    &tag[start..j],
                    (j + 1).min(bytes.len()),
                    Some(quote as char),
                )
            } else {
                let start = i;
                let mut j = start;
                while j < bytes.len() && !bytes[j].is_ascii_whitespace() && bytes[j] != b'>' {
                    j += 1;
                }
                (&tag[start..j], j, None)
            };
            let rewritten = self.rewrite_attr_value(attr, value, tag_name, quote, meta_image);
            if let Some(quote) = quote {
                out.push(quote);
            }
            out.push_str(&rewritten);
            if let Some(quote) = quote {
                out.push(quote);
            }
            i = next;
        }
        out
    }

    fn rewrite_attr_value(
        &self,
        attr: &str,
        value: &str,
        tag_name: &str,
        quote: Option<char>,
        meta_image: bool,
    ) -> String {
        let name = attr.to_ascii_lowercase();
        let raw = html_unescape(value);
        let ctx = self.config.context();
        let rewritten = match name.as_str() {
            "href" | "src" | "action" | "poster" | "data-src" | "formaction" | "background"
            | "cite" | "longdesc" | "xlink:href" | "data-lazy-src" | "data-original" => {
                ctx.rewrite_url(&raw, &self.base)
            }
            "data-bg" => {
                if raw.trim_start().starts_with("url(") {
                    Some(ctx.rewrite_css(&raw, &self.base))
                } else {
                    ctx.rewrite_url(&raw, &self.base)
                }
            }
            "data" if tag_name == "object" => ctx.rewrite_url(&raw, &self.base),
            "srcset" | "data-srcset" | "data-lazy-srcset" | "imagesrcset" => {
                Some(ctx.rewrite_srcset(&raw, &self.base))
            }
            "style" => Some(ctx.rewrite_css(&raw, &self.base)),
            "content" if tag_name == "meta" && meta_image => ctx.rewrite_url(&raw, &self.base),
            "content" if tag_name == "meta" => rewrite_meta_refresh(&raw, &self.base, &ctx),
            _ => None,
        };
        match rewritten {
            Some(value) => escape_html_attr(&value, quote),
            None => value.to_string(),
        }
    }
}

/// True when a `<meta>` tag's `property`/`name` names an image URL.
fn meta_is_image(tag: &str) -> bool {
    for attr in ["property", "name"] {
        let Some(value) = extract_attribute(tag, attr) else {
            continue;
        };
        let value = html_unescape(&value).trim().to_ascii_lowercase();
        if matches!(
            value.as_str(),
            "og:image" | "og:image:url" | "og:image:secure_url" | "twitter:image"
        ) {
            return true;
        }
    }
    false
}

fn tag_name(tag: &str) -> String {
    let rest = tag.trim_start_matches('<').trim_start_matches('/');
    let end = rest
        .find(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
        .unwrap_or(rest.len());
    rest[..end].to_ascii_lowercase()
}

fn find_tag_end(value: &str, from: usize) -> Option<usize> {
    let bytes = value.as_bytes();
    let mut quote = None;
    let mut i = from;
    while i < bytes.len() {
        match quote {
            Some(active) => {
                if bytes[i] == active {
                    quote = None;
                }
            }
            None => {
                if bytes[i] == b'"' || bytes[i] == b'\'' {
                    quote = Some(bytes[i]);
                } else if bytes[i] == b'>' {
                    return Some(i + 1);
                }
            }
        }
        i += 1;
    }
    None
}

fn rewrite_meta_refresh(value: &str, base: &Url, ctx: &UrlRewrite<'_>) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    let index = lower.find("url=")?;
    let (before, target) = value.split_at(index + 4);
    let target = target.trim();
    let rewritten = ctx.rewrite_url(target, base)?;
    Some(format!("{before}{rewritten}"))
}

fn html_unescape(value: &str) -> String {
    value
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

fn escape_html_attr(value: &str, quote: Option<char>) -> String {
    let mut out = value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    match quote {
        Some('"') => out = out.replace('"', "&quot;"),
        Some('\'') => out = out.replace('\'', "&#39;"),
        _ => {}
    }
    out
}

// ------------------------------------------------------------------- live fetch

/// Result of a live passthrough fetch.
#[derive(Debug, Clone)]
pub struct LiveResponse {
    pub status: u16,
    pub content_type: Option<String>,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Fetch a live URL for `missing_asset = "passthrough"`.
///
/// Redirects are followed manually and every hop is re-checked against
/// [`crate::client::ensure_public_url`], so a public URL cannot bounce the
/// fetcher into the loopback network. `allow_hosts` is optional; empty means
/// any public host.
pub async fn fetch_live(url: &str, allow_hosts: &[String], max_bytes: u64) -> Result<LiveResponse> {
    let mut current = Url::parse(url).map_err(|err| IaError::InvalidUrl(err.to_string()))?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(20))
        .build()?;
    for _ in 0..5 {
        crate::client::ensure_public_url(current.as_str()).await?;
        if !allow_hosts.is_empty() {
            let host = current.host_str().unwrap_or_default();
            if !allow_hosts
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(host))
            {
                return Err(IaError::InvalidUrl(format!(
                    "host {host:?} is not in wayback.passthrough_hosts"
                )));
            }
        }
        let response = client.get(current.clone()).send().await?;
        let status = response.status();
        if status.is_redirection() {
            let Some(location) = response.headers().get(reqwest::header::LOCATION) else {
                return Err(IaError::UpstreamStatus {
                    status: status.as_u16(),
                    url: current.to_string(),
                });
            };
            let location = location.to_str().map_err(|_| {
                IaError::InvalidUrl("redirect Location is not valid ASCII".to_string())
            })?;
            current = current
                .join(location)
                .map_err(|err| IaError::InvalidUrl(format!("invalid redirect target: {err}")))?;
            continue;
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(std::string::ToString::to_string);
        let headers = response
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (name.as_str().to_string(), value.to_string()))
            })
            .collect();
        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if body.len() as u64 + chunk.len() as u64 > max_bytes {
                return Err(IaError::PayloadTooLarge(current.to_string()));
            }
            body.extend_from_slice(&chunk);
        }
        return Ok(LiveResponse {
            status: status.as_u16(),
            content_type,
            headers,
            body,
        });
    }
    Err(IaError::InvalidUrl(format!(
        "too many redirects fetching {url}"
    )))
}

/// Parse the `Accept` header for a Memento TimeMap negotiation.
pub fn accepts_link_format(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("accept")
            && value
                .to_ascii_lowercase()
                .contains("application/link-format")
    })
}

/// Serialise `application/link-format` for a TimeMap.
pub fn link_format_timemap(
    original_url: &str,
    timegate_path: &str,
    captures: &[(String, String)],
) -> String {
    let mut lines = Vec::with_capacity(captures.len() + 2);
    lines.push(format!("<{}>; rel=\"original\"", escape_link(original_url)));
    lines.push(format!(
        "<{}>; rel=\"timegate\"",
        escape_link(timegate_path)
    ));
    for (timestamp, path) in captures {
        let datetime = http_date(timestamp)
            .map(|date| format!("; datetime=\"{date}\""))
            .unwrap_or_default();
        lines.push(format!(
            "<{}>; rel=\"memento\"{datetime}",
            escape_link(path)
        ));
    }
    lines.join(",\n")
}

fn escape_link(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '<' => out.push_str("%3C"),
            '>' => out.push_str("%3E"),
            '"' => out.push_str("%22"),
            ' ' => out.push_str("%20"),
            '\r' | '\n' => {}
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://example.com/dir/page.html?old=1").expect("url")
    }

    #[test]
    fn url_rewrite_table() {
        let base = base();
        let ts = "20200101000000";
        let cases = [
            ("a.css", "/web/20200101000000/https://example.com/dir/a.css"),
            (
                "/root.png",
                "/web/20200101000000/https://example.com/root.png",
            ),
            (
                "//cdn.example.com/x.js",
                "/web/20200101000000/https://cdn.example.com/x.js",
            ),
            (
                "../up?x=1#frag",
                "/web/20200101000000/https://example.com/up%3Fx=1%23frag",
            ),
            (
                "a%20b",
                "/web/20200101000000/https://example.com/dir/a%2520b",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(
                rewrite_url(input, &base, ts).as_deref(),
                Some(expected),
                "{input}"
            );
        }
        for preserved in [
            "mailto:archivist@example.com",
            "tel:+15551234",
            "javascript:void(0)",
            "data:image/png;base64,AAAA",
            "#top",
            "",
        ] {
            assert_eq!(rewrite_url(preserved, &base, ts), None, "{preserved}");
        }
    }

    #[test]
    fn rewrite_is_idempotent() {
        let base = Url::parse("https://example.com/").expect("url");
        let rewritten = rewrite_url("a", &base, "20200101000000").expect("rewritten");
        let parsed = Url::parse(&format!("http://mirror{rewritten}")).expect("replay url");
        assert_eq!(rewrite_url(&rewritten, &parsed, "20200101000000"), None);
    }

    #[test]
    fn srcset_keeps_descriptors() {
        let value = rewrite_srcset("small.png 1x, /large.png 2x", &base(), "20200101000000");
        assert_eq!(
            value,
            "/web/20200101000000/https://example.com/dir/small.png 1x, \
             /web/20200101000000/https://example.com/large.png 2x"
        );
    }

    #[test]
    fn css_urls_and_imports_are_rewritten() {
        let css = "@import \"theme/site.css\";\nbody { background: url(img\\ bg.png); }\n/* url(nope.png) */";
        let out = rewrite_css(css, &base(), "20200101000000");
        assert!(
            out.contains(
                "@import url(\"/web/20200101000000/https://example.com/dir/theme/site.css\")"
            ),
            "{out}"
        );
        assert!(
            out.contains("url(\"/web/20200101000000/https://example.com/dir/img%2520bg.png\")"),
            "{out}"
        );
        assert!(
            out.contains("url(nope.png)"),
            "comments stay untouched: {out}"
        );
    }

    #[test]
    fn css_hex_escape_is_decoded() {
        assert_eq!(css_unescape("a\\26 b"), "a&b");
        assert_eq!(css_unescape("img\\ bg.png"), "img bg.png");
    }

    #[test]
    fn html_rewrites_attributes_base_and_styles() {
        let html = r#"<html><head><base href="/assets/"></head><body>
            <a href="page2.html?x=1&amp;y=2">next</a>
            <img src="/i.png" srcset="a.png 1x, b.png 2x">
            <form action="search"><input style="background:url(bg.png)"></form>
            <style>@import url(print.css); .x{background:url(../x.png)}</style>
            <script src="/app.js"></script>
            <script>var u = "keep/me.js";</script>
            <a href="mailto:a@b">mail</a>
            <meta http-equiv="refresh" content="5; url=/next">
        </body></html>"#;
        let page = Url::parse("https://example.com/dir/page.html").expect("url");
        let out = rewrite_html(html, &page, "20200101000000");
        assert!(
            out.contains(
                r#"href="/web/20200101000000/https://example.com/assets/page2.html%3Fx=1&amp;y=2""#
            ),
            "{out}"
        );
        assert!(
            out.contains(r#"src="/web/20200101000000/https://example.com/i.png""#),
            "{out}"
        );
        assert!(
            out.contains(r#"srcset="/web/20200101000000/https://example.com/assets/a.png 1x, /web/20200101000000/https://example.com/assets/b.png 2x""#),
            "{out}"
        );
        assert!(
            out.contains(r#"action="/web/20200101000000/https://example.com/assets/search""#),
            "{out}"
        );
        assert!(
            out.contains("url(&quot;/web/20200101000000/https://example.com/assets/bg.png&quot;)")
        );
        assert!(out.contains("url(\"/web/20200101000000/https://example.com/assets/print.css\")"));
        assert!(
            out.contains(
                r#"<script src="/web/20200101000000/https://example.com/app.js"></script>"#
            ),
            "external script src must be rewritten: {out}"
        );
        assert!(
            out.contains("keep/me.js"),
            "script bodies are untouched: {out}"
        );
        assert!(out.contains(r#"href="mailto:a@b""#));
        assert!(
            out.contains("url=/web/20200101000000/https://example.com/next"),
            "{out}"
        );
    }

    #[test]
    fn base_href_is_resolved_before_rewriting() {
        let page = Url::parse("https://example.com/dir/page.html").expect("url");
        let base = effective_base(b"<base href='/assets/'>", &page);
        assert_eq!(base.as_str(), "https://example.com/assets/");
        let out = rewrite_html(
            "<base href='/assets/'><a href='x'>x</a>",
            &page,
            "20200101000000",
        );
        // The rewriter preserves the original quote style.
        assert!(
            out.contains("href='/web/20200101000000/https://example.com/assets/x'"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn streaming_matches_buffered_rewrite() {
        use futures::StreamExt;
        let html = "<a href='a'>x</a><style>.x{background:url(b.png)}</style>";
        let page = Url::parse("https://example.com/dir/page.html").expect("url");
        let expected = rewrite_html(html, &page, "20200101000000");
        let stream = rewrite_html_stream(
            html.as_bytes().to_vec(),
            page,
            "20200101000000".to_string(),
            7,
        );
        let mut stream = std::pin::pin!(stream);
        let mut out = Vec::new();
        while let Some(chunk) = stream.next().await {
            out.extend_from_slice(&chunk.expect("chunk"));
        }
        assert_eq!(String::from_utf8(out).expect("utf8"), expected);
    }

    #[test]
    fn http_response_head_is_parsed() {
        let payload = parse_http_response(
            b"HTTP/1.1 301 Moved\r\nContent-Type: text/html; charset=utf-8\r\n\
              Location: https://live.example/x\r\nSet-Cookie: a=b\r\n\r\n<body>",
        );
        assert_eq!(payload.status, 301);
        assert_eq!(
            payload.content_type.as_deref(),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(payload.body, b"<body>");
        let kept = sanitize_headers(&payload.headers);
        assert!(
            !kept
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        );
        assert!(
            !kept
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("set-cookie"))
        );
        assert!(
            !kept
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("location"))
        );
    }

    #[test]
    fn warc_extraction_returns_the_http_block_not_the_envelope() {
        let block = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\nhello";
        let mut warc = format!(
            "WARC/1.1\r\nWARC-Type: response\r\nContent-Length: {}\r\n\r\n",
            block.len()
        )
        .into_bytes();
        warc.extend_from_slice(block);
        assert_eq!(
            extract_warc_record(&warc, 0, block.len() as u64).expect("plain"),
            block
        );

        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&warc).expect("encode");
        let compressed = encoder.finish().expect("finish");
        assert_eq!(
            extract_warc_record(&compressed, 0, block.len() as u64).expect("gzip"),
            block
        );
    }

    #[test]
    fn gzip_response_body_is_decoded() {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(b"<html>ok</html>").expect("encode");
        let compressed = encoder.finish().expect("finish");
        let mut raw =
            b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Type: text/html\r\n\r\n"
                .to_vec();
        raw.extend_from_slice(&compressed);
        let payload = parse_http_response(&raw);
        assert_eq!(payload.body, b"<html>ok</html>");
    }

    #[test]
    fn memento_dates_round_trip() {
        assert_eq!(
            http_date("19981114114702").as_deref(),
            Some("Sat, 14 Nov 1998 11:47:02 GMT")
        );
        assert_eq!(
            parse_accept_datetime("Sat, 14 Nov 1998 11:47:02 GMT").as_deref(),
            Some("19981114114702")
        );
        assert_eq!(
            parse_accept_datetime("1998-11-14T11:47:02Z").as_deref(),
            Some("19981114114702")
        );
    }

    #[test]
    fn nearest_relation_is_directional() {
        assert_eq!(
            nearest_relation("20000101000000", "20000101000000"),
            NearestRelation::Exact
        );
        assert_eq!(
            nearest_relation("19990101000000", "20000101000000"),
            NearestRelation::Before
        );
        assert_eq!(
            nearest_relation("20010101000000", "20000101000000"),
            NearestRelation::After
        );
    }

    #[test]
    fn banner_names_the_capturer() {
        assert_eq!(
            capture_by_line("ia_wayback", "1998-11-14 11:47:02"),
            "captured by the Internet Archive on 1998-11-14 11:47:02 UTC"
        );
        assert_eq!(
            capture_by_line("crawl", "2026-11-02 08:00:00"),
            "captured by LocalWayback crawl on 2026-11-02 08:00:00 UTC"
        );
    }

    #[test]
    fn replay_path_escapes_structural_characters() {
        assert_eq!(
            replay_path("20200101000000", "http://a.example/x?y=1#z"),
            "/web/20200101000000/http://a.example/x%3Fy=1%23z"
        );
    }

    #[test]
    fn only_our_rewritten_paths_are_skipped() {
        let base = base();
        let ts = "20200101000000";
        assert_eq!(
            rewrite_url(
                "/web/20200101000000/https://example.com/dir/a.css",
                &base,
                ts
            ),
            None
        );
        assert_eq!(
            rewrite_url(
                "/web/20200101000000if_/https://example.com/dir/a.css",
                &base,
                ts
            ),
            None
        );
        assert_eq!(
            rewrite_url(
                "/web/20200101000000id_/https://example.com/dir/a.css",
                &base,
                ts
            ),
            None
        );
        // Looks like /web/ but is not our rewritten prefix: rewrite it.
        assert_eq!(
            rewrite_url("/web/app.js", &base, ts).as_deref(),
            Some("/web/20200101000000/https://example.com/web/app.js")
        );
        assert_eq!(
            rewrite_url("/web/123/https://example.com/x", &base, ts).as_deref(),
            Some("/web/20200101000000/https://example.com/web/123/https://example.com/x")
        );
        assert_eq!(
            rewrite_url("/web/20200101000000foo/x", &base, ts).as_deref(),
            Some("/web/20200101000000/https://example.com/web/20200101000000foo/x")
        );
    }

    #[test]
    fn lazy_attrs_object_meta_image_and_image_set_are_rewritten() {
        let page = Url::parse("https://example.com/dir/page.html").expect("url");
        let ts = "20200101000000";
        let html = r#"<html><head>
            <meta property="og:image" content="/og.png">
            <meta name="twitter:image" content="https://cdn.example.com/tw.jpg">
            <meta name="description" content="keep me">
        </head><body>
            <img data-lazy-src="/lazy.png" data-original="orig.png" data-bg="/bg.jpg">
            <img data-lazy-srcset="a.png 1x, b.png 2x">
            <object data="/movie.swf"></object>
            <div style="background-image:image-set('hi.png' 1x, url(lo.png) 2x)"></div>
        </body></html>"#;
        let out = rewrite_html(html, &page, ts);
        assert!(
            out.contains(r#"data-lazy-src="/web/20200101000000/https://example.com/lazy.png""#),
            "{out}"
        );
        assert!(
            out.contains(r#"data-original="/web/20200101000000/https://example.com/dir/orig.png""#),
            "{out}"
        );
        assert!(
            out.contains(r#"data-bg="/web/20200101000000/https://example.com/bg.jpg""#),
            "{out}"
        );
        assert!(
            out.contains(r#"data-lazy-srcset="/web/20200101000000/https://example.com/dir/a.png 1x, /web/20200101000000/https://example.com/dir/b.png 2x""#),
            "{out}"
        );
        assert!(
            out.contains(r#"<object data="/web/20200101000000/https://example.com/movie.swf""#),
            "{out}"
        );
        assert!(
            out.contains(
                r#"property="og:image" content="/web/20200101000000/https://example.com/og.png""#
            ),
            "{out}"
        );
        assert!(
            out.contains(r#"name="twitter:image" content="/web/20200101000000/https://cdn.example.com/tw.jpg""#),
            "{out}"
        );
        assert!(out.contains(r#"content="keep me""#), "{out}");
        assert!(
            out.contains(
                "image-set(&quot;/web/20200101000000/https://example.com/dir/hi.png&quot; 1x"
            ),
            "{out}"
        );
        assert!(
            out.contains("url(&quot;/web/20200101000000/https://example.com/dir/lo.png&quot;)"),
            "{out}"
        );
    }

    #[test]
    fn css_image_set_and_webkit_image_set_rewrite_strings() {
        let css = ".a{background-image:image-set(\"a.png\" 1x, \"b.png\" 2x);}\n.b{background-image:-webkit-image-set(url(c.png) 1x)}";
        let out = rewrite_css(css, &base(), "20200101000000");
        assert!(
            out.contains(
                "image-set(\"/web/20200101000000/https://example.com/dir/a.png\" 1x, \"/web/20200101000000/https://example.com/dir/b.png\" 2x)"
            ),
            "{out}"
        );
        assert!(
            out.contains("url(\"/web/20200101000000/https://example.com/dir/c.png\") 1x"),
            "{out}"
        );
    }

    #[test]
    fn html_and_css_decode_declared_charsets_to_utf8() {
        let meta = b"<html><head><meta charset=\"windows-1252\"></head><body>caf\xe9</body></html>";
        assert!(decode_html(meta, Some("text/html")).contains("café"));
        let http_equiv = b"<html><head><meta http-equiv=\"Content-Type\"             content=\"text/html; charset=windows-1252\"></head><body>na\xefve</body></html>";
        assert!(decode_html(http_equiv, Some("text/html")).contains("naïve"));
        let header = b"<p>caf\xe9</p>";
        assert!(decode_html(header, Some("text/html; charset=windows-1252")).contains("café"));
        let css = b"@charset \"windows-1252\";\n.x::after{content:'caf\xe9'}";
        assert!(decode_css(css, Some("text/css")).contains("café"));
        let css_header = b".x::after{content:'caf\xe9'}";
        assert!(decode_css(css_header, Some("text/css; charset=iso-8859-1")).contains("café"));
    }

    #[test]
    fn redirects_resolve_against_the_original_url_in_the_same_mode() {
        let base = Url::parse("https://example.com/dir/old").expect("url");
        let ts = "20200101000000";
        assert_eq!(
            rewrite_redirect_location("/next?x=1", &base, ts, "/web/", "").as_deref(),
            Some("/web/20200101000000/https://example.com/next%3Fx=1")
        );
        assert_eq!(
            rewrite_redirect_location("next", &base, ts, "/web/", "if_").as_deref(),
            Some("/web/20200101000000if_/https://example.com/dir/next")
        );
        assert_eq!(
            rewrite_redirect_location("https://other.example/x", &base, ts, "/r/tok/", "id_")
                .as_deref(),
            Some("/r/tok/20200101000000id_/https://other.example/x")
        );
        assert_eq!(
            rewrite_redirect_location("javascript:alert(1)", &base, ts, "/web/", ""),
            None
        );
    }

    #[test]
    fn replay_tokens_are_bound_to_timestamp_origin_and_expiry() {
        let secret = [7u8; 32];
        let origin = "http://example.com";
        let token = mint_replay_token(&secret, "20200101000000", origin, 1_000);
        assert!(verify_replay_token(
            &secret,
            &token,
            "20200101000000",
            origin,
            1_000 + 3600
        ));
        assert!(!verify_replay_token(
            &secret,
            &token,
            "20210101000000",
            origin,
            1_000 + 3600
        ));
        assert!(!verify_replay_token(
            &secret,
            &token,
            "20200101000000",
            "http://other.example",
            1_000 + 3600
        ));
        assert!(!verify_replay_token(
            &secret,
            &token,
            "20200101000000",
            origin,
            1_000 + REPLAY_TOKEN_TTL_SECS + 1
        ));
        assert!(!verify_replay_token(
            &[8u8; 32],
            &token,
            "20200101000000",
            origin,
            1_000
        ));
        assert!(!verify_replay_token(
            &secret,
            "garbage",
            "20200101000000",
            origin,
            1_000
        ));
    }

    #[test]
    fn token_rewriting_mints_per_target_host() {
        let page = Url::parse("https://example.com/page.html").expect("url");
        let config =
            RewriteConfig::with_token("20200101000000", [9u8; 32], 1_000, "/r/page-token/");
        let out = rewrite_html_with_config(
            r#"<img src="/a.png"><img src="https://cdn.example.net/b.png">"#,
            &page,
            &config,
        );
        let mut tokens = Vec::new();
        let mut rest = out.as_str();
        while let Some(index) = rest.find("/r/") {
            rest = &rest[index + 3..];
            if let Some((token, _)) = rest.split_once("/20200101000000/") {
                tokens.push(token.to_string());
            }
        }
        assert_eq!(tokens.len(), 2, "{out}");
        assert_ne!(tokens[0], tokens[1], "per-host tokens must differ: {out}");
        assert!(verify_replay_token(
            &[9u8; 32],
            &tokens[0],
            "20200101000000",
            "https://example.com",
            1_000
        ));
        assert!(verify_replay_token(
            &[9u8; 32],
            &tokens[1],
            "20200101000000",
            "https://cdn.example.net",
            1_000
        ));
        assert!(!verify_replay_token(
            &[9u8; 32],
            &tokens[1],
            "20200101000000",
            "https://example.com",
            1_000
        ));
    }

    #[test]
    fn sanitize_headers_drops_new_browser_policy_headers() {
        let headers = vec![
            ("Service-Worker-Allowed".to_string(), "/".to_string()),
            ("Access-Control-Allow-Origin".to_string(), "*".to_string()),
            (
                "Permissions-Policy".to_string(),
                "geolocation=()".to_string(),
            ),
            (
                "Cross-Origin-Opener-Policy".to_string(),
                "same-origin".to_string(),
            ),
            ("Referrer-Policy".to_string(), "unsafe-url".to_string()),
            ("Set-Cookie".to_string(), "a=b".to_string()),
            ("X-Keep".to_string(), "yes".to_string()),
        ];
        let out: Vec<String> = sanitize_headers(&headers)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(out, vec!["X-Keep".to_string()]);
    }

    #[test]
    fn meta_utf16_is_decoded_as_utf8() {
        let html = b"<html><head><meta charset=\"utf-16\"></head><body>caf\xc3\xa9</body></html>";
        assert!(decode_html(html, Some("text/html")).contains("café"));
    }

    #[test]
    fn shim_is_injected_after_doctype_or_html_when_head_is_missing() {
        let page = Url::parse("https://example.com/page").expect("url");
        let config =
            RewriteConfig::with_prefix("20200101000000", "/web/").with_shim("https://example.com");
        let out = rewrite_html_with_config("<!doctype html><p>hi</p>", &page, &config);
        assert!(
            out.starts_with("<!doctype html><head><script>window.__LW="),
            "{out}"
        );
        assert!(out.contains("</head><p>hi</p>"), "{out}");
        let out = rewrite_html_with_config("<html><body>hi</body></html>", &page, &config);
        assert!(out.starts_with("<html><head><script>window.__LW="), "{out}");
        assert!(out.contains("</head><body>hi</body>"), "{out}");

        // Streaming path must also inject the shim when there is no <head>.
        let stream =
            rewrite_html_stream_with_config(b"<!doctype html><p>hi</p>".to_vec(), page, config, 8);
        let body: Vec<u8> = futures::executor::block_on(futures::StreamExt::collect::<
            Vec<std::io::Result<Bytes>>,
        >(stream))
        .into_iter()
        .flat_map(|chunk| chunk.expect("chunk").to_vec())
        .collect();
        let text = String::from_utf8(body).expect("utf8");
        assert!(
            text.starts_with("<!doctype html><head><script>window.__LW="),
            "{text}"
        );
    }

    #[test]
    fn unterminated_image_set_is_not_rewritten_forever() {
        let css = ".a{background-image:image-set(\"a.png\" 1x";
        let out = rewrite_css(css, &base(), "20200101000000");
        assert!(out.contains("a.png"), "{out}");
    }

    #[test]
    fn link_format_lists_mementos() {
        let value = link_format_timemap(
            "http://a.example/x",
            "/web/timegate/http://a.example/x",
            &[(
                "19981114114702".to_string(),
                "/web/19981114114702/http://a.example/x".to_string(),
            )],
        );
        assert!(value.contains("rel=\"original\""));
        assert!(value.contains("rel=\"timegate\""));
        assert!(value.contains("rel=\"memento\""));
        assert!(value.contains("Sat, 14 Nov 1998 11:47:02 GMT"));
    }
}
