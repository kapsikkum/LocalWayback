//! Link extraction without a JavaScript engine (§8.5.6).
//!
//! A deliberately small HTML attribute scanner: it finds `href`/`src` values,
//! honours `<base href>` and `rel="nofollow"`, and reads
//! `<meta name="robots">`. It never executes anything and never builds a DOM.
//! The cap on returned links is the caller's (`max_outlinks`, default 5000).

use url::Url;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovered {
    pub url: String,
    pub nofollow: bool,
}

#[derive(Debug, Clone, Default)]
pub struct PageSignals {
    pub nofollow: bool,
    pub noindex: bool,
}

/// Extract followable links from an HTML body, resolved against `base`.
pub fn extract_links(body: &[u8], base: &Url, limit: usize) -> Vec<Discovered> {
    if limit == 0 {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(body);
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    let mut effective_base = base.clone();

    // A `<base href>` must be honoured before resolving the other links.
    if let Some(href) = find_tag_attribute(&text, "base", "href")
        && let Ok(url) = base.join(&unescape(&href))
        && matches!(url.scheme(), "http" | "https")
    {
        effective_base = url;
    }

    for tag in tags(&text) {
        let name = tag_name(&tag);
        let attr = match name {
            "a" | "area" => Some("href"),
            "link" | "img" | "script" | "iframe" | "source" | "video" | "audio" => Some("src"),
            _ => None,
        };
        let Some(attr) = attr else {
            continue;
        };
        // `<link href>` is the norm; accept href for it too.
        let raw = find_tag_attribute_in(&tag, attr).or_else(|| {
            (name == "link")
                .then(|| find_tag_attribute_in(&tag, "href"))
                .flatten()
        });
        let Some(raw) = raw else {
            continue;
        };
        let raw = unescape(&raw);
        let Some(url) = resolve(&effective_base, &raw) else {
            continue;
        };
        let nofollow = name == "a" && is_nofollow(&tag);
        if seen.insert(url.clone()) {
            out.push(Discovered { url, nofollow });
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

/// `url(...)` references in a stylesheet, capped by `limit`.
pub fn extract_css_urls(body: &[u8], base: &Url, limit: usize) -> Vec<Discovered> {
    let text = String::from_utf8_lossy(body);
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut index = 0usize;
    while out.len() < limit {
        let Some(found) = find_ci(bytes, b"url(", index) else {
            break;
        };
        index = found + 4;
        let rest = &text[index..];
        let rest = rest.trim_start();
        let (value, consumed) = if let Some(stripped) = rest.strip_prefix('"') {
            match stripped.split_once('"') {
                Some((value, tail)) => (value.to_string(), tail.len()),
                None => break,
            }
        } else if let Some(stripped) = rest.strip_prefix('\'') {
            match stripped.split_once('\'') {
                Some((value, tail)) => (value.to_string(), tail.len()),
                None => break,
            }
        } else {
            match rest.split_once(')') {
                Some((value, _)) => (value.trim().to_string(), 0),
                None => break,
            }
        };
        let _ = consumed;
        if let Some(url) = resolve(base, &value)
            && seen.insert(url.clone())
        {
            out.push(Discovered {
                url,
                nofollow: false,
            });
        }
    }
    out
}

/// Read `<meta name="robots" content="...">`.
pub fn page_signals(body: &[u8]) -> PageSignals {
    let text = String::from_utf8_lossy(body);
    let mut signals = PageSignals::default();
    for tag in tags(&text) {
        if tag_name(&tag) != "meta" {
            continue;
        }
        let Some(name) = find_tag_attribute_in(&tag, "name") else {
            continue;
        };
        if !name.eq_ignore_ascii_case("robots") && !name.eq_ignore_ascii_case("googlebot") {
            continue;
        }
        if let Some(content) = find_tag_attribute_in(&tag, "content") {
            let content = content.to_ascii_lowercase();
            signals.nofollow |= content.contains("nofollow");
            signals.noindex |= content.contains("noindex");
        }
    }
    signals
}

fn resolve(base: &Url, raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty()
        || raw.starts_with('#')
        || raw.starts_with("javascript:")
        || raw.starts_with("mailto:")
        || raw.starts_with("data:")
        || raw.starts_with("tel:")
    {
        return None;
    }
    let url = base.join(raw).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.to_string())
}

/// Iterate `<...>` tags. Comments and declarations are skipped.
fn tags(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut index = 0usize;
    while let Some(start) = bytes[index..].iter().position(|value| *value == b'<') {
        let start = index + start;
        let end = match bytes[start..].iter().position(|value| *value == b'>') {
            Some(offset) => start + offset,
            None => break,
        };
        if !text[start..].starts_with("</") && !text[start..].starts_with("<!") {
            out.push(text[start + 1..end].to_string());
        }
        index = end + 1;
        if index >= bytes.len() {
            break;
        }
    }
    out
}

fn tag_name(tag: &str) -> &str {
    tag.split(|ch: char| ch.is_ascii_whitespace() || ch == '/' || ch == '>')
        .next()
        .unwrap_or("")
}

fn is_nofollow(tag: &str) -> bool {
    find_tag_attribute_in(tag, "rel")
        .map(|value| value.to_ascii_lowercase().contains("nofollow"))
        .unwrap_or(false)
}

fn find_tag_attribute(text: &str, tag: &str, attr: &str) -> Option<String> {
    tags(text)
        .into_iter()
        .find(|candidate| tag_name(candidate).eq_ignore_ascii_case(tag))
        .and_then(|candidate| find_tag_attribute_in(&candidate, attr))
}

/// Find `attr = value` inside one tag string. Quoted and unquoted values are
/// accepted; the match must be a whole attribute name.
fn find_tag_attribute_in(tag: &str, attr: &str) -> Option<String> {
    let bytes = tag.as_bytes();
    let needle = attr.as_bytes();
    let mut index = 0usize;
    while let Some(found) = find_ci(bytes, needle, index) {
        let before_ok = found == 0 || {
            let before = bytes[found - 1];
            before.is_ascii_whitespace() || before == b'<' || before == b'/'
        };
        let after = found + needle.len();
        if !before_ok {
            index = after;
            continue;
        }
        let mut cursor = after;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= bytes.len() || bytes[cursor] != b'=' {
            index = after;
            continue;
        }
        cursor += 1;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= bytes.len() {
            return None;
        }
        let value = if bytes[cursor] == b'"' || bytes[cursor] == b'\'' {
            let quote = bytes[cursor];
            let start = cursor + 1;
            let end = bytes[start..]
                .iter()
                .position(|value| *value == quote)
                .map(|offset| start + offset)?;
            &tag[start..end]
        } else {
            let end = bytes[cursor..]
                .iter()
                .position(|value| value.is_ascii_whitespace())
                .map(|offset| cursor + offset)
                .unwrap_or(bytes.len());
            &tag[cursor..end]
        };
        return Some(value.to_string());
    }
    None
}

fn find_ci(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from >= haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
        .map(|offset| from + offset)
}

fn unescape(value: &str) -> String {
    value
        .replace("&amp;", "&")
        .replace("&#38;", "&")
        .replace("&#x26;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://example.org/docs/start.html").expect("url")
    }

    #[test]
    fn extraction_table() {
        let html = br##"
            <html><head><base href="https://example.org/"></head>
            <body>
              <a href="/a">A</a>
              <a href="b.html">B</a>
              <a href="/c" rel="nofollow">C</a>
              <a href="#frag">skip</a>
              <a href="mailto:x@example.org">skip</a>
              <img src="/img/logo.png">
              <script src="https://cdn.example.net/app.js"></script>
            </body></html>"##;
        let links = extract_links(html, &base(), 100);
        let urls: Vec<&str> = links.iter().map(|link| link.url.as_str()).collect();
        assert_eq!(
            urls,
            vec![
                "https://example.org/a",
                "https://example.org/b.html",
                "https://example.org/c",
                "https://example.org/img/logo.png",
                "https://cdn.example.net/app.js",
            ]
        );
        assert!(
            links
                .iter()
                .find(|link| link.url.ends_with("/c"))
                .expect("c")
                .nofollow
        );
    }

    #[test]
    fn limit_is_respected() {
        let html = (0..20)
            .map(|index| format!("<a href=\"/p{index}\">x</a>"))
            .collect::<String>();
        assert_eq!(extract_links(html.as_bytes(), &base(), 5).len(), 5);
    }

    #[test]
    fn meta_robots_is_read() {
        let html = br#"<meta name="robots" content="noindex, nofollow">"#;
        let signals = page_signals(html);
        assert!(signals.noindex);
        assert!(signals.nofollow);
    }

    #[test]
    fn css_urls_are_extracted() {
        let css = br#"body { background: url('/bg.png'); } @font-face { src: url("font.woff2"); }"#;
        let urls: Vec<String> = extract_css_urls(css, &base(), 10)
            .into_iter()
            .map(|link| link.url)
            .collect();
        assert_eq!(
            urls,
            vec![
                "https://example.org/bg.png",
                "https://example.org/docs/font.woff2"
            ]
        );
    }
}
