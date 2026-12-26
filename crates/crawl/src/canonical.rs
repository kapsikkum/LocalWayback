//! URL canonicalisation shared with the Wayback index.
//!
//! `url_key` comes from `localwayback_ia::canonical`, so a URL enqueued by the
//! crawler and a URL looked up by replay produce the same key. On top of that
//! the crawler:
//!
//! * lowercases the host, drops the fragment and the default port;
//! * collapses duplicate path slashes and resolves `.`/`..` (via `url`);
//! * strips configured tracking parameters (`utm_*`, `fbclid`, ...);
//! * **preserves query order** in `Canonical::url` while using the sorted
//!   `url_key` as the dedupe identity.
//!
//! The verbatim operator URL is never rewritten in place: callers store
//! `Canonical::url` for display and `url_key` for identity.

use std::collections::BTreeSet;

use url::Url;

use localwayback_ia::canonical::url_key;

/// Query parameters removed before a URL enters the frontier.
pub const DEFAULT_TRACKING_PARAMS: &[&str] = &[
    "fbclid",
    "gclid",
    "gclsrc",
    "dclid",
    "msclkid",
    "yclid",
    "twclid",
    "igshid",
    "mc_cid",
    "mc_eid",
    "ref",
    "_ga",
    "_gl",
    "vero_id",
    "wickedid",
    "oly_anon_id",
    "oly_enc_id",
    "rb_click_id",
];

#[derive(Debug, Clone)]
pub struct Canonical {
    /// Operator-visible URL: fragment gone, tracking gone, query order kept.
    pub url: String,
    /// SURT-ish identity, shared with replay.
    pub url_key: String,
    /// Lowercase host (no port).
    pub host: String,
    /// Path plus query, used for robots matching.
    pub path_and_query: String,
}

impl Canonical {
    pub fn depth_key(&self) -> &str {
        &self.url_key
    }
}

#[derive(Debug, Clone)]
pub struct Canonicalizer {
    tracking: BTreeSet<String>,
}

impl Default for Canonicalizer {
    fn default() -> Self {
        Self::new(&[])
    }
}

impl Canonicalizer {
    /// `extra` extends (does not replace) the built-in tracking list.
    pub fn new(extra: &[String]) -> Self {
        let mut tracking: BTreeSet<String> = DEFAULT_TRACKING_PARAMS
            .iter()
            .map(|value| (*value).to_string())
            .collect();
        for value in extra {
            let value = value.trim().to_ascii_lowercase();
            if !value.is_empty() {
                tracking.insert(value);
            }
        }
        Self { tracking }
    }

    pub fn is_tracking(&self, name: &str) -> bool {
        let name = name.to_ascii_lowercase();
        name.starts_with("utm_") || self.tracking.contains(&name)
    }

    /// Canonicalise an absolute (or scheme-less HTTP) URL.
    pub fn canonicalize(&self, input: &str) -> Option<Canonical> {
        let mut url = parse(input)?;

        // `url` already lowercases the host and drops a default port on parse,
        // but normalise explicitly so `set_path` cannot reintroduce a mismatch.
        let host = url.host_str()?.to_ascii_lowercase();
        if host.is_empty() {
            return None;
        }
        if let Some(port) = url.port()
            && is_default_port(&url, port)
        {
            let _ = url.set_port(None);
        }

        url.set_fragment(None);

        let path = collapse_slashes(url.path());
        let path = if path.is_empty() {
            "/".to_string()
        } else {
            path
        };
        url.set_path(&path);

        if let Some(query) = url.query() {
            let filtered = filter_query(query, self);
            if filtered.is_empty() {
                url.set_query(None);
            } else {
                url.set_query(Some(&filtered));
            }
        }

        let url_key = url_key(url.as_str())?;
        let path_and_query = match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_string(),
        };

        Some(Canonical {
            url: url.to_string(),
            url_key,
            host,
            path_and_query,
        })
    }
}

/// Read an address the way people type it: `example.com/page` and
/// `example.com:8080` get `https://`. Returns `None` unless the result is an
/// http(s) URL with a host.
pub fn typed_url(input: &str) -> Option<Url> {
    let input = input.trim();
    let absolute = if input.contains("://") {
        input.to_string()
    } else {
        format!("https://{}", input.trim_start_matches('/'))
    };
    let url = Url::parse(&absolute).ok()?;
    (matches!(url.scheme(), "http" | "https") && url.host_str().is_some_and(|h| !h.is_empty()))
        .then_some(url)
}

fn parse(input: &str) -> Option<Url> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = match Url::parse(trimmed) {
        Ok(url) => url,
        Err(url::ParseError::RelativeUrlWithoutBase) => {
            Url::parse(&format!("http://{trimmed}")).ok()?
        }
        Err(_) => return None,
    };
    matches!(parsed.scheme(), "http" | "https").then_some(parsed)
}

fn is_default_port(url: &Url, port: u16) -> bool {
    matches!((url.scheme(), port), ("http", 80) | ("https", 443))
}

fn collapse_slashes(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let mut previous_slash = false;
    for ch in path.chars() {
        if ch == '/' {
            if previous_slash {
                continue;
            }
            previous_slash = true;
        } else {
            previous_slash = false;
        }
        out.push(ch);
    }
    out
}

/// Rebuild the query preserving the raw spelling and order of every retained
/// pair, so `?b=2&a=1` stays `?b=2&a=1` even though the key sorts it.
fn filter_query(query: &str, canonicalizer: &Canonicalizer) -> String {
    let mut kept = Vec::new();
    for part in query.split('&') {
        if part.is_empty() {
            continue;
        }
        let name = part.split_once('=').map(|(name, _)| name).unwrap_or(part);
        let decoded = url::form_urlencoded::parse(name.as_bytes())
            .next()
            .map(|(name, _)| name.into_owned())
            .unwrap_or_else(|| name.to_string());
        if canonicalizer.is_tracking(&decoded) {
            continue;
        }
        kept.push(part);
    }
    kept.join("&")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canon(input: &str) -> Canonical {
        Canonicalizer::default()
            .canonicalize(input)
            .expect("canonical")
    }

    #[test]
    fn canonicalisation_table() {
        let cases = [
            (
                "HTTPS://Example.COM:443/a/./b/../c#frag",
                "https://example.com/a/c",
            ),
            ("http://example.com:80/x", "http://example.com/x"),
            ("https://example.com/a//b///c", "https://example.com/a/b/c"),
            ("https://example.com", "https://example.com/"),
            ("example.org/docs", "http://example.org/docs"),
        ];
        for (input, expected) in cases {
            assert_eq!(canon(input).url, expected, "{input}");
        }
    }

    #[test]
    fn tracking_params_are_stripped_but_order_is_kept() {
        let got = canon("https://example.com/p?b=2&utm_source=news&a=1&fbclid=x&ref=home");
        assert_eq!(got.url, "https://example.com/p?b=2&a=1");
        assert_eq!(got.url_key, "com,example)/p?a=1&b=2");
    }

    #[test]
    fn http_and_https_share_one_key() {
        assert_eq!(
            canon("http://example.com/a").url_key,
            canon("https://example.com/a").url_key
        );
    }

    #[test]
    fn custom_tracking_param_is_honoured() {
        let canonicalizer = Canonicalizer::new(&["campaign".to_string()]);
        let got = canonicalizer
            .canonicalize("https://example.com/?campaign=spring&keep=1")
            .expect("canonical");
        assert_eq!(got.url, "https://example.com/?keep=1");
    }

    #[test]
    fn non_http_schemes_are_rejected() {
        assert!(
            Canonicalizer::default()
                .canonicalize("file:///etc/passwd")
                .is_none()
        );
        assert!(
            Canonicalizer::default()
                .canonicalize("mailto:a@b.example")
                .is_none()
        );
    }
}
