//! Token-gated RSS 2.0 / Atom feeds for saved searches (§11).
//!
//! The raw token is part of the URL. Only its digest is stored; the database
//! lookup uses the embedded saved-search id and compares digests in constant
//! time. Feeds never consult a session and never expose private or embargoed
//! items. XML is hand-written and every user value is escaped.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use localwayback_core::repos::items::ItemRecord;
use localwayback_core::repos::saved_searches::{self, ResolvedSavedSearch, SavedSearchRecord};
use localwayback_core::search;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use time::macros::format_description;

use crate::AppState;

const RSS_CONTENT_TYPE: &str = "application/rss+xml; charset=utf-8";
const ATOM_CONTENT_TYPE: &str = "application/atom+xml; charset=utf-8";

/// `GET /feeds/search/{file}` where `file` is `<token>.xml` or `<token>.atom`.
pub async fn serve(State(state): State<Arc<AppState>>, Path(file): Path<String>) -> Response {
    let (format, token) = match file.rsplit_once('.') {
        Some((token, "xml")) => (Format::Rss, token),
        Some((token, "atom")) => (Format::Atom, token),
        _ => return not_found(),
    };
    if token.is_empty() || token.len() > 128 {
        return not_found();
    }

    let record = match saved_searches::resolve_feed_token(&state.pool, token).await {
        Ok(Some(record)) => record,
        Ok(None) => return not_found(),
        Err(err) => {
            tracing::error!(error = %err, "feed token lookup failed");
            return server_error();
        }
    };
    let resolved = match saved_searches::resolve(&state.pool, &record).await {
        Ok(resolved) => resolved,
        Err(localwayback_core::CoreError::NotFound(_)) => return not_found(),
        Err(err) => {
            tracing::error!(error = %err, saved_search = %record.id, "saved search could not resolve");
            return server_error();
        }
    };
    let page = match search::visible_for_feed(
        &state.pool,
        &resolved.query,
        &resolved.filter,
        resolved.sort,
        saved_searches::FEED_ENTRY_LIMIT,
    )
    .await
    {
        Ok(page) => page,
        Err(err) => {
            tracing::error!(error = %err, saved_search = %record.id, "feed search failed");
            return server_error();
        }
    };

    let base = state.config.server.base_url.trim_end_matches('/');
    let body = match format {
        Format::Rss => rss_document(base, token, &record, &resolved, &page.items),
        Format::Atom => atom_document(base, token, &record, &resolved, &page.items),
    };
    let content_type = match format {
        Format::Rss => RSS_CONTENT_TYPE,
        Format::Atom => ATOM_CONTENT_TYPE,
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "feed not found\n",
    )
        .into_response()
}

fn server_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "feed could not be generated\n",
    )
        .into_response()
}

#[derive(Clone, Copy)]
enum Format {
    Rss,
    Atom,
}

fn search_link(base: &str, resolved: &ResolvedSavedSearch) -> String {
    let mut params = vec![format!("q={}", percent_encode(&resolved.query))];
    if let Some(origin) = &resolved.filters.origin {
        params.push(format!("origin={}", percent_encode(origin)));
    }
    if let Some(kind) = &resolved.filters.media_kind {
        params.push(format!("media_kind={}", percent_encode(kind)));
    }
    if let Some(collection) = &resolved.filters.collection {
        params.push(format!("collection={}", percent_encode(collection)));
    }
    if let Some(tag) = &resolved.filters.tag {
        params.push(format!("tag={}", percent_encode(tag)));
    }
    format!("{base}/search?{}", params.join("&"))
}

fn rss_document(
    base: &str,
    token: &str,
    record: &SavedSearchRecord,
    resolved: &ResolvedSavedSearch,
    items: &[ItemRecord],
) -> String {
    let html = search_link(base, resolved);
    let title = format!("LocalWayback search: {}", record.name);
    let description = format!("Saved search {:?} on LocalWayback", record.query);
    let mut out = String::new();
    out.push_str("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
    out.push_str("<rss version=\"2.0\" xmlns:atom=\"http://www.w3.org/2005/Atom\">\n");
    out.push_str("<channel>\n");
    push_element(&mut out, "title", &title);
    push_element(&mut out, "link", &html);
    push_element(&mut out, "description", &description);
    push_element(&mut out, "language", "en");
    let now = OffsetDateTime::now_utc();
    push_element(&mut out, "lastBuildDate", &rss_date(now));
    out.push_str(&format!(
        "<atom:link href=\"{}\" rel=\"self\" type=\"application/rss+xml\"/>\n",
        escape_xml(&format!("{base}/feeds/search/{token}.xml"))
    ));
    for item in items {
        let link = format!("{base}/items/{}", item.id);
        out.push_str("<item>\n");
        push_element(&mut out, "title", &item.title);
        push_element(&mut out, "link", &link);
        out.push_str(&format!(
            "<guid isPermaLink=\"true\">{}</guid>\n",
            escape_xml(&link)
        ));
        push_element(&mut out, "pubDate", &rss_date(timestamp(item.created_at)));
        push_element(&mut out, "description", &item_summary(item));
        out.push_str("</item>\n");
    }
    out.push_str("</channel>\n</rss>\n");
    out
}

fn atom_document(
    base: &str,
    token: &str,
    record: &SavedSearchRecord,
    resolved: &ResolvedSavedSearch,
    items: &[ItemRecord],
) -> String {
    let html = search_link(base, resolved);
    let title = format!("LocalWayback search: {}", record.name);
    let now = OffsetDateTime::now_utc();
    let mut out = String::new();
    out.push_str("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
    out.push_str("<feed xmlns=\"http://www.w3.org/2005/Atom\">\n");
    push_element(&mut out, "title", &title);
    push_element(&mut out, "id", &html);
    out.push_str(&format!(
        "<link rel=\"alternate\" href=\"{}\"/>\n",
        escape_xml(&html)
    ));
    out.push_str(&format!(
        "<link rel=\"self\" type=\"application/atom+xml\" href=\"{}\"/>\n",
        escape_xml(&format!("{base}/feeds/search/{token}.atom"))
    ));
    push_element(&mut out, "updated", &rfc3339(now));
    out.push_str("<author><name>LocalWayback</name></author>\n");
    for item in items {
        let link = format!("{base}/items/{}", item.id);
        let updated = rfc3339(timestamp(item.created_at));
        out.push_str("<entry>\n");
        push_element(&mut out, "title", &item.title);
        out.push_str(&format!(
            "<link rel=\"alternate\" href=\"{}\"/>\n",
            escape_xml(&link)
        ));
        push_element(&mut out, "id", &link);
        push_element(&mut out, "published", &updated);
        push_element(&mut out, "updated", &updated);
        push_element(&mut out, "summary", &item_summary(item));
        out.push_str("</entry>\n");
    }
    out.push_str("</feed>\n");
    out
}

fn item_summary(item: &ItemRecord) -> String {
    item.description
        .as_deref()
        .or(item.original_filename.as_deref())
        .unwrap_or("")
        .chars()
        .take(2_000)
        .collect()
}

fn timestamp(ms: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(ms.div_euclid(1_000)).unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

fn rss_date(value: OffsetDateTime) -> String {
    const FORMAT: &[time::format_description::FormatItem<'static>] =
        format_description!("[day] [month repr:short] [year] [hour]:[minute]:[second] GMT");
    value
        .format(FORMAT)
        .unwrap_or_else(|_| "Thu, 01 Jan 1970 00:00:00 GMT".to_string())
}

fn rfc3339(value: OffsetDateTime) -> String {
    value
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

fn push_element(out: &mut String, name: &str, value: &str) {
    out.push('<');
    out.push_str(name);
    out.push('>');
    out.push_str(&escape_xml(value));
    out.push_str("</");
    out.push_str(name);
    out.push_str(">\n");
}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Escape text for XML and drop control characters XML 1.0 cannot carry.
fn escape_xml(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(ch),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_escaping_covers_hostile_text() {
        let escaped = escape_xml("A & B <script>\"x\"'y'\u{1}");
        assert_eq!(
            escaped,
            "A &amp; B &lt;script&gt;&quot;x&quot;&apos;y&apos;"
        );
        assert!(!escaped.contains('<'));
    }

    #[test]
    fn rss_dates_are_rfc_822() {
        let value = OffsetDateTime::from_unix_timestamp(1_700_000_000).expect("ts");
        let text = rss_date(value);
        assert!(text.ends_with(" GMT"), "{text}");
        assert!(text.contains("Nov"), "{text}");
    }

    #[test]
    fn atom_dates_are_rfc_3339() {
        let value = OffsetDateTime::from_unix_timestamp(1_700_000_000).expect("ts");
        assert_eq!(rfc3339(value), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn query_values_are_encoded() {
        assert_eq!(percent_encode("a b&c"), "a%20b%26c");
    }
}
