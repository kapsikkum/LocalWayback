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
    /// Part of the page itself (stylesheet, picture, script, font, media)
    /// rather than a link to another page.
    pub asset: bool,
}

#[derive(Debug, Clone, Default)]
pub struct PageSignals {
    pub nofollow: bool,
    pub noindex: bool,
}

/// Extract links and page assets from an HTML body, resolved against `base`.
///
/// A URL used both as a link and as an asset is reported as an asset, so a
/// page never loses its pictures to the link rules.
pub fn extract_links(body: &[u8], base: &Url, limit: usize) -> Vec<Discovered> {
    if limit == 0 {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(body);
    let mut effective_base = base.clone();

    // A `<base href>` must be honoured before resolving the other links.
    if let Some(href) = find_tag_attribute(&text, "base", "href")
        && let Ok(url) = base.join(&unescape(&href))
        && matches!(url.scheme(), "http" | "https")
    {
        effective_base = url;
    }

    let mut found = Links::new(limit);
    for tag in tags(&text) {
        let name = tag_name(&tag).to_ascii_lowercase();
        let attr = |attr: &str| find_tag_attribute_in(&tag, attr).map(|raw| unescape(&raw));
        match name.as_str() {
            "a" | "area" => {
                if let Some(raw) = attr("href") {
                    found.add(&effective_base, &raw, is_nofollow(&tag), false);
                }
            }
            "iframe" | "frame" => {
                if let Some(raw) = attr("src") {
                    found.add(&effective_base, &raw, false, false);
                }
            }
            "link" => {
                let raw = attr("href").or_else(|| attr("src"));
                let rel = attr("rel").unwrap_or_default();
                if let Some(raw) = raw
                    && let Some(asset) = link_rel_kind(&rel)
                {
                    found.add(&effective_base, &raw, false, asset);
                }
            }
            "img" | "script" | "source" | "video" | "audio" | "track" | "embed" | "input"
            | "image" | "use" | "object" | "body" | "table" | "td" | "th" => {
                // `data-src` and friends are what lazy-loading pages carry
                // until their script runs, which the archive never does.
                for key in [
                    "src",
                    "data-src",
                    "data-original",
                    "poster",
                    "data",
                    "background",
                    "xlink:href",
                ] {
                    if let Some(raw) = attr(key) {
                        found.add(&effective_base, &raw, false, true);
                    }
                }
                if matches!(name.as_str(), "image" | "use")
                    && let Some(raw) = attr("href")
                {
                    found.add(&effective_base, &raw, false, true);
                }
                for key in ["srcset", "data-srcset"] {
                    if let Some(raw) = attr(key) {
                        for candidate in srcset_urls(&raw) {
                            found.add(&effective_base, candidate, false, true);
                        }
                    }
                }
            }
            _ => {}
        }
        if let Some(style) = attr("style") {
            for url in css_references(&style) {
                found.add(&effective_base, &url, false, true);
            }
        }
    }
    for css in style_blocks(&text) {
        for url in css_references(css) {
            found.add(&effective_base, &url, false, true);
        }
    }
    found.out
}

struct Links {
    limit: usize,
    index: std::collections::HashMap<String, usize>,
    out: Vec<Discovered>,
}

impl Links {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            index: std::collections::HashMap::new(),
            out: Vec::new(),
        }
    }

    fn add(&mut self, base: &Url, raw: &str, nofollow: bool, asset: bool) {
        let Some(url) = resolve(base, raw) else {
            return;
        };
        if let Some(position) = self.index.get(&url) {
            let known = &mut self.out[*position];
            known.asset |= asset;
            return;
        }
        if self.out.len() >= self.limit {
            return;
        }
        self.index.insert(url.clone(), self.out.len());
        self.out.push(Discovered {
            url,
            nofollow,
            asset,
        });
    }
}

/// `Some(true)` for a `<link>` that is part of the page, `Some(false)` for one
/// that points at another page, `None` for connection hints.
fn link_rel_kind(rel: &str) -> Option<bool> {
    let rel = rel.to_ascii_lowercase();
    let has = |name: &str| rel.split_ascii_whitespace().any(|part| part == name);
    if has("preconnect") || has("dns-prefetch") || has("pingback") || has("webmention") {
        return None;
    }
    Some(
        rel.is_empty()
            || rel.contains("stylesheet")
            || rel.contains("icon")
            || has("preload")
            || has("modulepreload")
            || has("manifest"),
    )
}

/// The URLs of a `srcset`. Candidates are separated by a comma followed by
/// white space, so a comma inside a URL is kept.
fn srcset_urls(value: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = value.trim_start_matches(|ch: char| ch.is_ascii_whitespace() || ch == ',');
    while !rest.is_empty() {
        let end = rest
            .find(|ch: char| ch.is_ascii_whitespace())
            .unwrap_or(rest.len());
        let (url, tail) = rest.split_at(end);
        let bare = url.trim_end_matches(',');
        if !bare.is_empty() {
            out.push(bare);
        }
        let tail = if bare.len() < url.len() {
            tail
        } else {
            tail.split_once(',').map(|(_, tail)| tail).unwrap_or("")
        };
        rest = tail.trim_start_matches(|ch: char| ch.is_ascii_whitespace() || ch == ',');
    }
    out
}

/// The text of every `<style>` element.
fn style_blocks(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut index = 0usize;
    while let Some(start) = find_ci(bytes, b"<style", index) {
        let Some(open) = bytes[start..].iter().position(|value| *value == b'>') else {
            break;
        };
        let open = start + open + 1;
        let Some(end) = find_ci(bytes, b"</style", open) else {
            break;
        };
        out.push(&text[open..end]);
        index = end + 7;
    }
    out
}

/// `url(...)` and `@import "..."` references in a stylesheet, capped by
/// `limit`. Everything a stylesheet names is an asset of the page.
pub fn extract_css_urls(body: &[u8], base: &Url, limit: usize) -> Vec<Discovered> {
    let text = String::from_utf8_lossy(body);
    let mut found = Links::new(limit);
    for url in css_references(&text) {
        found.add(base, &url, false, true);
    }
    found.out
}

fn css_references(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut index = 0usize;
    while let Some(found) = find_ci(bytes, b"url(", index) {
        index = found + 4;
        let rest = text[index..].trim_start();
        let value = match rest.as_bytes().first() {
            Some(b'"') => rest[1..].split_once('"').map(|(value, _)| value),
            Some(b'\'') => rest[1..].split_once('\'').map(|(value, _)| value),
            _ => rest.split_once(')').map(|(value, _)| value.trim()),
        };
        let Some(value) = value else {
            continue;
        };
        out.push(value.to_string());
    }
    index = 0;
    while let Some(found) = find_ci(bytes, b"@import", index) {
        index = found + 7;
        let rest = text[index..].trim_start();
        let value = match rest.as_bytes().first() {
            Some(b'"') => rest[1..].split_once('"').map(|(value, _)| value),
            Some(b'\'') => rest[1..].split_once('\'').map(|(value, _)| value),
            _ => None,
        };
        if let Some(value) = value {
            out.push(value.to_string());
        }
    }
    out
}

/// Read `<meta name="robots" content="...">`.
pub fn page_signals(body: &[u8]) -> PageSignals {
    let text = String::from_utf8_lossy(body);
    let mut signals = PageSignals::default();
    for tag in tags(&text) {
        if !tag_name(&tag).eq_ignore_ascii_case("meta") {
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

    fn found(html: &str) -> Vec<(String, bool)> {
        extract_links(html.as_bytes(), &base(), 100)
            .into_iter()
            .map(|link| {
                (
                    link.url
                        .trim_start_matches("https://example.org")
                        .to_string(),
                    link.asset,
                )
            })
            .collect()
    }

    #[test]
    fn everything_a_page_shows_is_an_asset() {
        let html = r#"<LINK REL="stylesheet" HREF="/a.css"><link rel="canonical" href="/page">
            <link rel="preconnect" href="https://fonts.example.net">
            <IMG SRC="/b.png"><img data-src="/lazy.png" srcset="/c.png 1x, /d,e.png 2x">
            <div style="background:url('/f.png')"></div><video poster="/g.png"></video>
            <style>@import "/h.css"; p { background: url(/i.png) }</style><a href="/next">n</a>"#;
        assert_eq!(
            found(html),
            [
                ("/a.css", true),
                ("/page", false),
                ("/b.png", true),
                ("/lazy.png", true),
                ("/c.png", true),
                ("/d,e.png", true),
                ("/f.png", true),
                ("/g.png", true),
                ("/next", false),
                ("/i.png", true),
                ("/h.css", true),
            ]
            .map(|(url, asset)| (url.to_string(), asset))
        );
    }

    #[test]
    fn a_picture_that_is_also_linked_stays_an_asset() {
        assert_eq!(
            found(r#"<a href="/x.png"><img src="/x.png"></a>"#),
            [("/x.png".to_string(), true)]
        );
    }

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
