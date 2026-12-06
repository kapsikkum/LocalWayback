//! Raw and download endpoints for item payloads.
//!
//! Bytes are streamed from storage with `Range` support. A mid-stream backend
//! failure ends the body with an error, which aborts the connection; the
//! response is never padded to a partial success.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::header::{
    ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG,
    IF_NONE_MATCH, IF_RANGE,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use localwayback_auth::Viewer;
use localwayback_core::Access;
use localwayback_core::repos::items::ItemRecord;
use localwayback_storage::{ByteRange, StorageError};
use tokio_util::io::ReaderStream;

use crate::AppState;
use crate::api::{ApiError, ApiResult, item_or_404};

const OCTET_STREAM: &str = "application/octet-stream";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeRequest {
    Full,
    Partial(ByteRange),
    Unsatisfiable,
}

/// Parse one `Range: bytes=...` request against a known object size.
///
/// Multi-range requests are treated as unsatisfiable rather than silently
/// combined: the API only promises single contiguous ranges.
pub fn parse_range(value: Option<&str>, size: u64) -> RangeRequest {
    let Some(value) = value else {
        return RangeRequest::Full;
    };
    let value = value.trim();
    let Some(spec) = value.strip_prefix("bytes=") else {
        return RangeRequest::Unsatisfiable;
    };
    let spec = spec.trim();
    if spec.is_empty() || spec.contains(',') {
        return RangeRequest::Unsatisfiable;
    }
    let Some((start, end)) = spec.split_once('-') else {
        return RangeRequest::Unsatisfiable;
    };
    if start.is_empty() {
        let Some(suffix) = end.parse::<u64>().ok().filter(|value| *value > 0) else {
            return RangeRequest::Unsatisfiable;
        };
        if size == 0 {
            return RangeRequest::Unsatisfiable;
        }
        let start = size.saturating_sub(suffix);
        return match ByteRange::new(start, size) {
            Ok(range) => RangeRequest::Partial(range),
            Err(_) => RangeRequest::Unsatisfiable,
        };
    }
    let Ok(start) = start.parse::<u64>() else {
        return RangeRequest::Unsatisfiable;
    };
    if start >= size {
        return RangeRequest::Unsatisfiable;
    }
    let end_exclusive = if end.is_empty() {
        size
    } else {
        let Ok(end_inclusive) = end.parse::<u64>() else {
            return RangeRequest::Unsatisfiable;
        };
        if end_inclusive < start {
            return RangeRequest::Unsatisfiable;
        }
        end_inclusive.saturating_add(1).min(size)
    };
    match ByteRange::new(start, end_exclusive) {
        Ok(range) => RangeRequest::Partial(range),
        Err(_) => RangeRequest::Unsatisfiable,
    }
}

pub fn etag_for(blake3_hex: &str) -> String {
    format!("\"{blake3_hex}\"")
}

pub fn if_none_match(headers: &HeaderMap, etag: &str) -> bool {
    let Some(value) = headers.get(IF_NONE_MATCH).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    value
        .split(',')
        .map(str::trim)
        .any(|candidate| candidate == etag || candidate == "*")
}

fn if_range_matches(headers: &HeaderMap, etag: &str) -> bool {
    match headers.get(IF_RANGE).and_then(|v| v.to_str().ok()) {
        Some(value) => value.trim() == etag,
        None => true,
    }
}

/// Sanitise a download filename: ASCII, no separators, no CR/LF/quotes.
pub fn safe_filename(name: &str, fallback: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | ' ' | '(' | ')') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    out = out
        .trim_matches(|ch: char| ch == '.' || ch == ' ')
        .to_string();
    if out.is_empty() || out == "_" {
        out = fallback.to_string();
    }
    out.chars().take(120).collect()
}

fn content_disposition(disposition: &str, filename: &str) -> String {
    let encoded: String = filename
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'~') {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect();
    format!("{disposition}; filename=\"{filename}\"; filename*=UTF-8''{encoded}")
}

fn content_type(item: &ItemRecord) -> String {
    let raw = item
        .mime
        .as_deref()
        .or(item.mime_claimed.as_deref())
        .unwrap_or(OCTET_STREAM);
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > 128 || raw.chars().any(|ch| ch.is_control()) {
        return OCTET_STREAM.to_string();
    }
    raw.to_string()
}

/// Active content that must never render inline on the application origin.
///
/// Any XML flavour is included: an XML document in the XHTML namespace runs
/// script even when served as `text/xml` or `application/xml`.
fn is_dangerous_inline(mime: &str) -> bool {
    let lower = mime.to_ascii_lowercase();
    let essence = lower.split(';').next().unwrap_or("").trim();
    essence.starts_with("text/html")
        || essence.starts_with("text/xml")
        || essence.starts_with("text/xsl")
        || essence.starts_with("text/cache-manifest")
        || essence.starts_with("text/javascript")
        || essence.starts_with("application/xml")
        || essence.starts_with("application/xhtml")
        || essence.starts_with("application/javascript")
        || essence.starts_with("application/x-javascript")
        || essence.starts_with("application/ecmascript")
        || essence.starts_with("application/x-shockwave-flash")
        || essence.starts_with("image/svg")
        || essence.ends_with("+xml")
}

/// CSP applied to every raw or download response so that, even if a browser
/// decides to render the payload, it runs in an opaque origin with no scripts.
/// PDFs are the one exception: Chromium's viewer refuses to open sandboxed PDFs.
fn payload_csp(mime: &str) -> &'static str {
    if mime.to_ascii_lowercase().starts_with("application/pdf") {
        "default-src 'none'; frame-ancestors 'self'"
    } else {
        "default-src 'none'; style-src 'unsafe-inline'; img-src data:; media-src 'self'; sandbox; frame-ancestors 'self'"
    }
}

pub async fn raw(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    serve(state, id, headers, false, Method::GET, access).await
}

pub async fn raw_head(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    serve(state, id, headers, false, Method::HEAD, access).await
}

pub async fn download(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    serve(state, id, headers, true, Method::GET, access).await
}

pub async fn download_head(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    serve(state, id, headers, true, Method::HEAD, access).await
}

async fn serve(
    state: Arc<AppState>,
    id: String,
    headers: HeaderMap,
    attachment: bool,
    method: Method,
    access: Access,
) -> Response {
    match serve_inner(state, &id, &headers, attachment, method, access).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn serve_inner(
    state: Arc<AppState>,
    id: &str,
    headers: &HeaderMap,
    attachment: bool,
    method: Method,
    access: Access,
) -> ApiResult<Response> {
    let item = item_or_404(&state, id, access).await?;
    let Some(blob_hash) = item.primary_blob_hash.clone() else {
        return Err(ApiError::not_found(format!("item {id} has no payload")));
    };
    let Some(blob) = localwayback_core::repos::blobs::get(&state.pool, &blob_hash).await? else {
        return Err(ApiError::not_found(format!("blob {blob_hash}")));
    };
    let size = u64::try_from(blob.size_bytes).unwrap_or(0);
    let etag = etag_for(&blob_hash);

    if if_none_match(headers, &etag) {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        let head = response.headers_mut();
        head.insert(ETAG, header_value(&etag));
        head.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        return Ok(response);
    }

    let requested = headers
        .get(axum::http::header::RANGE)
        .and_then(|value| value.to_str().ok());
    let range_request = if if_range_matches(headers, &etag) {
        parse_range(requested, size)
    } else {
        RangeRequest::Full
    };

    if range_request == RangeRequest::Unsatisfiable {
        let mut response = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
        response
            .headers_mut()
            .insert(CONTENT_RANGE, header_value(&format!("bytes */{size}")));
        response
            .headers_mut()
            .insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        return Ok(response);
    }

    let mime = content_type(&item);
    let inline = !attachment && !is_dangerous_inline(&mime);
    let fallback = safe_filename(&format!("item-{id}"), "download");
    let filename = safe_filename(
        item.original_filename.as_deref().unwrap_or(&item.title),
        &fallback,
    );
    let disposition = content_disposition(if inline { "inline" } else { "attachment" }, &filename);

    let (status, start, end) = match range_request {
        RangeRequest::Full => (StatusCode::OK, 0, size),
        RangeRequest::Partial(range) => (StatusCode::PARTIAL_CONTENT, range.start, range.end),
        RangeRequest::Unsatisfiable => {
            return Err(ApiError::new(
                StatusCode::RANGE_NOT_SATISFIABLE,
                "Range",
                "the requested range is not satisfiable",
            ));
        }
    };

    let mut response_headers = vec![
        (CONTENT_TYPE, header_value(&mime)),
        (ETAG, header_value(&etag)),
        (ACCEPT_RANGES, HeaderValue::from_static("bytes")),
        (CONTENT_DISPOSITION, header_value(&disposition)),
        (
            axum::http::header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ),
        (
            axum::http::header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(payload_csp(&mime)),
        ),
        (
            CONTENT_LENGTH,
            header_value(&(end.saturating_sub(start)).to_string()),
        ),
    ];
    // PLAN §2.4: every download names where the bytes came from.
    response_headers.push((
        axum::http::HeaderName::from_static("x-lw-origin"),
        header_value(&item.origin),
    ));
    response_headers.push((
        axum::http::HeaderName::from_static("x-lw-sha256"),
        header_value(&blob.sha256_hex),
    ));
    if let Some(upstream) = item
        .source_ref
        .as_deref()
        .filter(|value| value.starts_with("http://") || value.starts_with("https://"))
    {
        response_headers.push((
            axum::http::HeaderName::from_static("x-lw-upstream-url"),
            header_value(upstream),
        ));
    }
    // Only a real capture time is reported: the blob must be the stored payload
    // of capture rows that all agree on one `captured_at`. Plain uploads, IA
    // items and WARC containers have no single capture time, so the header is
    // omitted for them rather than guessed.
    match captured_at_header(&state.pool, &blob_hash).await {
        Ok(Some(value)) => response_headers.push((
            axum::http::HeaderName::from_static("x-lw-captured-at"),
            header_value(&value),
        )),
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(blob = %blob_hash, error = %err, "capture time lookup failed");
        }
    }
    if status == StatusCode::PARTIAL_CONTENT {
        response_headers.push((
            CONTENT_RANGE,
            header_value(&format!("bytes {start}-{}/{size}", end.saturating_sub(1))),
        ));
    }

    if method == Method::HEAD {
        // A HEAD must not promise a length that no replica can serve.
        state
            .router
            .check_readable(&blob_hash)
            .await
            .map_err(read_error)?;
        let mut response = status.into_response();
        for (name, value) in response_headers {
            response.headers_mut().insert(name, value);
        }
        return Ok(response);
    }

    let range = if status == StatusCode::PARTIAL_CONTENT {
        Some(ByteRange::new(start, end).map_err(|err| {
            ApiError::new(StatusCode::RANGE_NOT_SATISFIABLE, "Range", err.to_string())
        })?)
    } else {
        None
    };
    let reader = state
        .router
        .get(&blob_hash, range)
        .await
        .map_err(read_error)?;

    let body = Body::from_stream(ReaderStream::new(reader));
    let mut response = Response::builder()
        .status(status)
        .body(body)
        .map_err(|err| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Response",
                err.to_string(),
            )
        })?;
    for (name, value) in response_headers {
        response.headers_mut().insert(name, value);
    }
    Ok(response)
}

/// Map a failure to start a read onto a response, before any header is sent.
///
/// Every replica gone (file missing or wrong size) is a definite loss: 410. A
/// transient backend failure with no usable replica is 503.
fn read_error(err: StorageError) -> ApiError {
    match err {
        StorageError::NotFound(hash) => ApiError::not_found(format!("blob {hash}")),
        StorageError::ReplicaMissing(hash) => ApiError::new(
            StatusCode::GONE,
            "Payload Missing",
            format!("every stored copy of blob {hash} is missing or damaged"),
        ),
        StorageError::NoReplica(_) => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "No Replica",
            "no readable replica is available for this item",
        ),
        other => ApiError::from(other),
    }
}

/// RFC 3339 UTC capture time for a payload blob, when exactly one is known.
async fn captured_at_header(
    pool: &sqlx::AnyPool,
    blob_hash: &str,
) -> Result<Option<String>, sqlx::Error> {
    let (min, max): (Option<i64>, Option<i64>) = localwayback_core::db::query_as(
        "SELECT MIN(captured_at), MAX(captured_at) FROM web_captures
         WHERE payload_blob_hash = ? AND captured_at IS NOT NULL",
    )
    .bind(blob_hash)
    .fetch_one(pool)
    .await?;
    Ok(match (min, max) {
        (Some(min), Some(max)) if min == max => format_capture_time(min),
        _ => None,
    })
}

/// `captured_at` is stored in epoch milliseconds.
fn format_capture_time(epoch_ms: i64) -> Option<String> {
    time::OffsetDateTime::from_unix_timestamp(epoch_ms.div_euclid(1000))
        .ok()?
        .format(&time::format_description::well_known::Rfc3339)
        .ok()
}

fn header_value(value: &str) -> HeaderValue {
    HeaderValue::from_str(value).unwrap_or_else(|_| HeaderValue::from_static(""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_are_half_open() {
        assert_eq!(parse_range(None, 100), RangeRequest::Full);
        let RangeRequest::Partial(range) = parse_range(Some("bytes=0-9"), 100) else {
            panic!("range");
        };
        assert_eq!((range.start, range.end), (0, 10));
        let RangeRequest::Partial(range) = parse_range(Some("bytes=90-"), 100) else {
            panic!("range");
        };
        assert_eq!((range.start, range.end), (90, 100));
        let RangeRequest::Partial(range) = parse_range(Some("bytes=-10"), 100) else {
            panic!("range");
        };
        assert_eq!((range.start, range.end), (90, 100));
        let RangeRequest::Partial(range) = parse_range(Some("bytes=95-200"), 100) else {
            panic!("range");
        };
        assert_eq!((range.start, range.end), (95, 100));
    }

    #[test]
    fn bad_ranges_are_unsatisfiable() {
        assert_eq!(
            parse_range(Some("bytes=100-"), 100),
            RangeRequest::Unsatisfiable
        );
        assert_eq!(
            parse_range(Some("bytes=9-1"), 100),
            RangeRequest::Unsatisfiable
        );
        assert_eq!(
            parse_range(Some("bytes=0-1,4-5"), 100),
            RangeRequest::Unsatisfiable
        );
        assert_eq!(
            parse_range(Some("items=0-1"), 100),
            RangeRequest::Unsatisfiable
        );
        assert_eq!(
            parse_range(Some("bytes=-0"), 100),
            RangeRequest::Unsatisfiable
        );
        assert_eq!(
            parse_range(Some("bytes=0-0"), 0),
            RangeRequest::Unsatisfiable
        );
    }

    #[test]
    fn capture_time_is_rfc3339_utc() {
        assert_eq!(
            format_capture_time(1_457_049_600_000).as_deref(),
            Some("2016-03-04T00:00:00Z")
        );
        assert_eq!(
            format_capture_time(0).as_deref(),
            Some("1970-01-01T00:00:00Z")
        );
    }

    #[test]
    fn etag_negotiation_is_exact() {
        let mut headers = HeaderMap::new();
        headers.insert(IF_NONE_MATCH, HeaderValue::from_static("\"abc\", \"def\""));
        assert!(if_none_match(&headers, "\"def\""));
        assert!(!if_none_match(&headers, "\"ghi\""));
        headers.insert(IF_NONE_MATCH, HeaderValue::from_static("*"));
        assert!(if_none_match(&headers, "\"anything\""));
    }

    #[test]
    fn filenames_cannot_inject_headers() {
        let name = safe_filename("evil\r\nX-Evil: 1\"quote\".txt", "download");
        assert!(!name.contains('\r'));
        assert!(!name.contains('\n'));
        assert!(!name.contains('"'));
        assert!(!name.contains('/'));
        assert!(!name.contains('\\'));
        let disposition = content_disposition("attachment", &name);
        assert!(!disposition.contains('\r'));
        assert!(!disposition.contains('\n'));
        assert!(disposition.contains("filename*=UTF-8''"));
    }

    #[test]
    fn dangerous_mime_is_attachment() {
        assert!(is_dangerous_inline("text/html; charset=utf-8"));
        assert!(is_dangerous_inline("image/svg+xml"));
        assert!(is_dangerous_inline("text/xml"));
        assert!(is_dangerous_inline("Application/XML; charset=utf-8"));
        assert!(is_dangerous_inline("application/rss+xml"));
        assert!(!is_dangerous_inline("image/png"));
        assert!(!is_dangerous_inline("application/pdf"));
    }
}
