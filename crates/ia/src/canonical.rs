//! URL canonicalisation for the Wayback index.
//!
//! `url_key` is SURT-ish and deliberately scheme-independent, so `http://` and
//! `https://` share one key and a range scan on `(url_key, timestamp_14)` is a
//! single B-tree walk. The original URL is always stored verbatim alongside it.
//!
//! Examples:
//!
//! | input | key |
//! |---|---|
//! | `http://www.Example.com:80/a/B?b=2&a=1#frag` | `com,example,www)/a/B?a=1&b=2` |
//! | `https://example.com` | `com,example)/` |

use url::Url;

/// Canonical sort key for a URL. Fragments are dropped, the host is reversed
/// and lowercased, default ports removed, and query parameters sorted.
pub fn url_key(input: &str) -> Option<String> {
    let url = parse(input)?;
    let host = url.host_str()?.to_ascii_lowercase();
    let mut key = String::new();

    // SURT reverses host labels so all captures of a domain sort together.
    let labels: Vec<&str> = host.split('.').collect();
    for (index, label) in labels.iter().rev().enumerate() {
        if index > 0 {
            key.push(',');
        }
        key.push_str(label);
    }
    if let Some(port) = url.port() {
        key.push(':');
        key.push_str(&port.to_string());
    }
    key.push(')');

    let path = url.path();
    if path.is_empty() {
        key.push('/');
    } else {
        key.push_str(path);
    }

    if let Some(query) = url.query() {
        let mut pairs: Vec<(&str, &str)> = query
            .split('&')
            .filter(|part| !part.is_empty())
            .map(|part| part.split_once('=').unwrap_or((part, "")))
            .collect();
        pairs.sort_unstable();
        if !pairs.is_empty() {
            key.push('?');
            for (index, (name, value)) in pairs.iter().enumerate() {
                if index > 0 {
                    key.push('&');
                }
                key.push_str(name);
                if !value.is_empty() {
                    key.push('=');
                    key.push_str(value);
                }
            }
        }
    }

    Some(key)
}

/// Reversed-host SURT prefix for one host, including the closing `)` that
/// separates a host from its path: `example.com` -> `com,example)`.
///
/// A numeric port is part of the host identity, so `example.com:8443` ->
/// `com,example:8443)` is a separate host from `example.com`. Domain wildcard
/// searches (`*.example.com`) therefore cover default-port keys only; port
/// variants are separate hosts.
/// Returns `None` for an empty or malformed host.
pub fn host_key(host: &str) -> Option<String> {
    let trimmed = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    let (host_part, port) = match trimmed.rsplit_once(':') {
        Some((left, port)) if !port.is_empty() && port.chars().all(|ch| ch.is_ascii_digit()) => {
            (left, Some(port))
        }
        _ => (trimmed.as_str(), None),
    };
    if host_part.is_empty() || host_part.starts_with('.') || host_part.ends_with('.') {
        return None;
    }
    let labels: Vec<&str> = host_part
        .split('.')
        .filter(|label| !label.is_empty())
        .collect();
    if labels.is_empty()
        || labels
            .iter()
            .any(|label| label.contains('/') || label.contains('?') || label.contains('#'))
    {
        return None;
    }
    let mut key = labels.iter().rev().copied().collect::<Vec<_>>().join(",");
    if let Some(port) = port {
        key.push(':');
        key.push_str(port);
    }
    key.push(')');
    Some(key)
}

/// Lexicographic half-open range for every key starting with `prefix`.
/// Queries use `column >= low AND column < high` so an index on the column is
/// walked instead of a `LIKE` scan.
pub fn prefix_range(prefix: &str) -> (String, String) {
    let low = prefix.to_string();
    let mut chars: Vec<char> = prefix.chars().collect();
    let mut high = None;
    while let Some(ch) = chars.pop() {
        if let Some(next) = char::from_u32(u32::from(ch) + 1) {
            chars.push(next);
            high = Some(chars.iter().collect());
            break;
        }
    }
    (low, high.unwrap_or_else(|| format!("{prefix}\u{10FFFF}")))
}

/// Keys to try when resolving a lookup, most specific first: the exact key,
/// then the `www.` toggle, then the trailing-slash toggle.
pub fn url_key_variants(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Some(url) = parse(input) else {
        return out;
    };
    push_unique(&mut out, url_key(input));

    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let toggled_host = if let Some(rest) = host.strip_prefix("www.") {
        Some(rest.to_string())
    } else if host.contains('.') {
        Some(format!("www.{host}"))
    } else {
        None
    };
    if let Some(toggled) = toggled_host {
        let mut other = url.clone();
        if other.set_host(Some(&toggled)).is_ok()
            && let Some(key) = url_key(other.as_str())
        {
            push_unique(&mut out, Some(key));
        }
    }

    if url.path() == "/" || url.path().is_empty() {
        return out;
    }
    let mut slashed = url.clone();
    let path = if url.path().ends_with('/') {
        url.path().trim_end_matches('/').to_string()
    } else {
        format!("{}/", url.path())
    };
    slashed.set_path(&path);
    push_unique(&mut out, url_key(slashed.as_str()));
    out
}

fn push_unique(out: &mut Vec<String>, key: Option<String>) {
    if let Some(key) = key
        && !out.contains(&key)
    {
        out.push(key);
    }
}

fn parse(input: &str) -> Option<Url> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(url) = Url::parse(trimmed) {
        // `example.com:8080/page` parses as the scheme `example.com`; a digit
        // straight after the colon means a host and port was typed.
        let host_and_port = url.path().starts_with(|ch: char| ch.is_ascii_digit());
        if !host_and_port {
            return matches!(url.scheme(), "http" | "https").then_some(url);
        }
    }
    // CDX rows occasionally omit the scheme.
    Url::parse(&format!("http://{trimmed}")).ok()
}

/// Turn `YYYYMMDDhhmmss` into epoch milliseconds, when it parses.
pub fn timestamp_14_to_ms(timestamp_14: &str) -> Option<i64> {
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
    let time = time::Time::from_hms(hour, minute, second).ok()?;
    let datetime = date.with_time(time).assume_utc();
    Some(datetime.unix_timestamp().saturating_mul(1000))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalisation_table() {
        let cases = [
            (
                "http://www.Example.com:80/a/B?b=2&a=1#frag",
                "com,example,www)/a/B?a=1&b=2",
            ),
            ("https://example.com", "com,example)/"),
            (
                "https://example.com/path?z=9&y=8",
                "com,example)/path?y=8&z=9",
            ),
            ("http://example.com/path", "com,example)/path"),
            (
                "https://example.com:8443/path?q=1",
                "com,example:8443)/path?q=1",
            ),
            (
                "example.org/docs/start.html#top",
                "org,example)/docs/start.html",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(url_key(input).as_deref(), Some(expected), "{input}");
        }
    }

    #[test]
    fn http_and_https_share_a_key() {
        assert_eq!(
            url_key("http://example.com/a"),
            url_key("https://example.com/a")
        );
    }

    #[test]
    fn fragment_and_query_order_are_ignored() {
        assert_eq!(
            url_key("http://example.com/a?b=2&a=1#one"),
            url_key("https://example.com/a?a=1&b=2#two")
        );
    }

    #[test]
    fn variants_cover_www_and_trailing_slash() {
        let variants = url_key_variants("https://example.com/docs");
        assert!(variants.contains(&"com,example)/docs".to_string()));
        assert!(variants.contains(&"com,example,www)/docs".to_string()));
        assert!(variants.contains(&"com,example)/docs/".to_string()));
    }

    #[test]
    fn host_key_reverses_labels_and_keeps_ports() {
        assert_eq!(host_key("example.com").as_deref(), Some("com,example)"));
        assert_eq!(
            host_key("WWW.Example.COM.").as_deref(),
            Some("com,example,www)")
        );
        assert_eq!(
            host_key("example.com:8443").as_deref(),
            Some("com,example:8443)")
        );
        assert_eq!(host_key(""), None);
        assert_eq!(host_key("example.com/path"), None);
    }

    #[test]
    fn prefix_range_covers_the_whole_prefix() {
        let (low, high) = prefix_range("com,example)/docs/");
        assert_eq!(low, "com,example)/docs/");
        assert!(high.as_str() > low.as_str());
        assert!("com,example)/docs/a" >= low.as_str());
        assert!("com,example)/docs/a" < high.as_str());
        assert!("com,example)/docs/" < high.as_str());
        assert!("com,example)/docs0" >= high.as_str());
    }

    #[test]
    fn prefix_range_handles_unicode_prefixes() {
        let (low, high) = prefix_range("com,example)/café");
        assert_eq!(low, "com,example)/café");
        assert_eq!(high, "com,example)/cafê");
        let inside = "com,example)/café/logo";
        assert!(inside >= low.as_str());
        assert!(inside < high.as_str());
        assert!("com,example)/cafê/logo" >= high.as_str());
    }

    #[test]
    fn timestamps_round_trip() {
        assert_eq!(timestamp_14_to_ms("19981114114702"), Some(911_044_022_000));
        assert_eq!(timestamp_14_to_ms("nope"), None);
    }
}
