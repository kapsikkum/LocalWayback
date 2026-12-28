//! Declared seed scope (§8.5.1).
//!
//! The scope is the promise the crawler makes to the operator: a URL that does
//! not match is counted and dropped, never fetched. Matching is deliberately
//! boring and total (no database lookups, no network) so the same function can
//! be used by the frontier, the admin dry run and the tests.

use serde::{Deserialize, Serialize};

use crate::canonical::Canonical;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MatchKind {
    #[default]
    Prefix,
    Host,
    Domain,
    /// A restricted glob over the full URL (`^`/`$` are stripped). The
    /// implementation is glob, not a full regex engine, so patterns are
    /// ReDoS-proof by construction.
    Regex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OverwritePolicy {
    Always,
    #[default]
    RevisitIfUnchanged,
    SkipIfArchived,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Scope {
    #[serde(rename = "match")]
    pub match_kind: MatchKind,
    pub value: String,
    pub same_host: bool,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub max_depth: u32,
    pub max_pages: u64,
    pub max_bytes: u64,
    pub max_duration_s: u64,
    pub accept_mime: Vec<String>,
    pub deny_mime: Vec<String>,
    pub max_object_bytes: u64,
    pub respect_nofollow: bool,
    pub extract_assets: bool,
    pub revisit_min_interval_h: u64,
    pub overwrite_policy: OverwritePolicy,
}

impl Default for Scope {
    fn default() -> Self {
        Self {
            match_kind: MatchKind::Prefix,
            value: String::new(),
            same_host: false,
            include: Vec::new(),
            exclude: Vec::new(),
            max_depth: 6,
            max_pages: 2_000,
            max_bytes: 5 * 1024 * 1024 * 1024,
            max_duration_s: 3_600,
            accept_mime: vec![
                "text/html".to_string(),
                "text/css".to_string(),
                "application/javascript".to_string(),
                "image/*".to_string(),
                "font/*".to_string(),
            ],
            deny_mime: vec!["video/*".to_string(), "application/zip".to_string()],
            max_object_bytes: 256 * 1024 * 1024,
            respect_nofollow: true,
            extract_assets: true,
            revisit_min_interval_h: 168,
            overwrite_policy: OverwritePolicy::RevisitIfUnchanged,
        }
    }
}

impl Scope {
    pub fn from_json(text: &str) -> crate::Result<Self> {
        Ok(serde_json::from_str(text)?)
    }

    pub fn to_json(&self) -> crate::Result<String> {
        Ok(serde_json::to_string(self)?)
    }

    /// Does `url` fall inside this scope, given the seed host?
    pub fn allows(&self, seed_host: &str, url: &Canonical) -> bool {
        if !self.match_kind_allows(seed_host, url) {
            return false;
        }
        if self.same_host && bare_host(&url.host) != bare_host(seed_host) {
            return false;
        }
        if !self.include.is_empty()
            && !self
                .include
                .iter()
                .any(|pattern| glob_match(pattern, &url.url))
        {
            return false;
        }
        !self.excludes(url)
    }

    /// True when an `exclude` pattern names `url`. Applies to page parts too.
    pub fn excludes(&self, url: &Canonical) -> bool {
        self.exclude
            .iter()
            .any(|pattern| glob_match(pattern, &url.url))
    }

    fn match_kind_allows(&self, _seed_host: &str, url: &Canonical) -> bool {
        let value = self.value.trim();
        match self.match_kind {
            MatchKind::Prefix => {
                if value.is_empty() {
                    return true;
                }
                let value = value.trim_end_matches('*');
                if value.starts_with("http://") || value.starts_with("https://") {
                    // Sites redirect between http/https and with/without
                    // `www.`; both spellings are the same site to a person.
                    bare_url(&url.url).starts_with(&bare_url(value))
                } else {
                    // Treat a bare value as a host/path prefix.
                    let suffix = value.trim_start_matches('/');
                    url.host == suffix
                        || url.host.starts_with(&format!("{suffix}."))
                        || url
                            .path_and_query
                            .trim_start_matches('/')
                            .starts_with(suffix)
                }
            }
            MatchKind::Host => value.eq_ignore_ascii_case(&url.host),
            MatchKind::Domain => {
                let value = value.trim_start_matches("www.").to_ascii_lowercase();
                url.host == value || url.host.ends_with(&format!(".{value}"))
            }
            MatchKind::Regex => {
                let trimmed = value.strip_prefix('^').unwrap_or(value);
                let pattern = trimmed.strip_suffix('$').unwrap_or(trimmed);
                glob_match(pattern, &url.url)
            }
        }
    }

    /// MIME policy applied after the response headers are known. An empty
    /// accept list means "anything not denied".
    pub fn allows_mime(&self, mime: &str) -> bool {
        let mime = mime.split(';').next().unwrap_or(mime).trim();
        if self.deny_mime.iter().any(|rule| mime_matches(rule, mime)) {
            return false;
        }
        self.accept_mime.is_empty() || self.accept_mime.iter().any(|rule| mime_matches(rule, mime))
    }

    /// Whether an already-archived URL may be skipped for this run.
    pub fn may_skip_archived(&self) -> bool {
        self.overwrite_policy == OverwritePolicy::SkipIfArchived
    }
}

fn bare_host(host: &str) -> &str {
    host.strip_prefix("www.").unwrap_or(host)
}

/// `url` without its scheme and a leading `www.`, host lowercased.
fn bare_url(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let (host, path) = match rest.find(['/', '?', '#']) {
        Some(index) => rest.split_at(index),
        None => (rest, "/"),
    };
    format!("{}{path}", bare_host(&host.to_ascii_lowercase()))
}

fn mime_matches(rule: &str, mime: &str) -> bool {
    let rule = rule.trim().to_ascii_lowercase();
    let mime = mime.trim().to_ascii_lowercase();
    if rule == "*" || rule == "*/*" {
        return true;
    }
    if let Some(prefix) = rule.strip_suffix("/*") {
        return mime == prefix || mime.starts_with(&format!("{prefix}/"));
    }
    rule == mime
}

/// Glob matcher with `*`, `?`, `[...]` classes and `\` escapes. Linear-ish
/// backtracking, bounded by input lengths (no recursion on `*`).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;

    while t < text.len() {
        if p < pattern.len() {
            match pattern[p] {
                '*' => {
                    star = Some((p, t));
                    p += 1;
                    continue;
                }
                '?' => {
                    p += 1;
                    t += 1;
                    continue;
                }
                '[' => {
                    if let Some((matched, next)) = match_class(&pattern, p, text[t]) {
                        if matched {
                            p = next;
                            t += 1;
                            continue;
                        }
                    } else if pattern[p] == text[t] {
                        p += 1;
                        t += 1;
                        continue;
                    }
                }
                '\\' if p + 1 < pattern.len() => {
                    if pattern[p + 1] == text[t] {
                        p += 2;
                        t += 1;
                        continue;
                    }
                }
                ch if ch == text[t] => {
                    p += 1;
                    t += 1;
                    continue;
                }
                _ => {}
            }
        }
        match star {
            Some((star_p, star_t)) => {
                p = star_p + 1;
                t = star_t + 1;
                star = Some((star_p, star_t + 1));
            }
            None => return false,
        }
    }

    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

fn match_class(pattern: &[char], start: usize, ch: char) -> Option<(bool, usize)> {
    let mut index = start + 1;
    let negated = pattern
        .get(index)
        .is_some_and(|value| *value == '!' || *value == '^');
    if negated {
        index += 1;
    }
    let mut matched = false;
    let mut first = true;
    while index < pattern.len() {
        if pattern[index] == ']' && !first {
            return Some((matched != negated, index + 1));
        }
        first = false;
        if index + 2 < pattern.len() && pattern[index + 1] == '-' && pattern[index + 2] != ']' {
            let low = pattern[index];
            let high = pattern[index + 2];
            if low <= ch && ch <= high {
                matched = true;
            }
            index += 3;
        } else {
            if pattern[index] == ch {
                matched = true;
            }
            index += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical::Canonicalizer;

    fn canon(input: &str) -> Canonical {
        Canonicalizer::default()
            .canonicalize(input)
            .expect("canonical")
    }

    #[test]
    fn scope_filter_table() {
        let cases = [
            // (scope, url, expected)
            (
                Scope {
                    match_kind: MatchKind::Prefix,
                    value: "https://example.org/docs/".to_string(),
                    ..Scope::default()
                },
                "https://example.org/docs/intro",
                true,
            ),
            (
                Scope {
                    match_kind: MatchKind::Prefix,
                    value: "https://example.org/docs/".to_string(),
                    ..Scope::default()
                },
                "https://example.org/blog/post",
                false,
            ),
            (
                Scope {
                    match_kind: MatchKind::Domain,
                    value: "example.org".to_string(),
                    ..Scope::default()
                },
                "https://static.example.org/style.css",
                true,
            ),
            (
                Scope {
                    match_kind: MatchKind::Domain,
                    value: "example.org".to_string(),
                    ..Scope::default()
                },
                "https://notexample.org/",
                false,
            ),
            (
                Scope {
                    match_kind: MatchKind::Host,
                    value: "example.org".to_string(),
                    same_host: true,
                    ..Scope::default()
                },
                "https://www.example.org/",
                false,
            ),
            (
                Scope {
                    exclude: vec!["*/logout*".to_string(), "*?replytocom=*".to_string()],
                    ..Scope::default()
                },
                "https://example.org/logout?next=/",
                false,
            ),
            (
                Scope {
                    include: vec!["*/docs/*".to_string()],
                    ..Scope::default()
                },
                "https://example.org/docs/a",
                true,
            ),
            (
                Scope {
                    include: vec!["*/docs/*".to_string()],
                    ..Scope::default()
                },
                "https://example.org/blog/a",
                false,
            ),
        ];
        for (scope, url, expected) in cases {
            assert_eq!(
                scope.allows("example.org", &canon(url)),
                expected,
                "{url} with {scope:?}"
            );
        }
    }

    #[test]
    fn a_prefix_survives_https_and_www_redirects() {
        let scope = Scope {
            value: "http://Example.org".to_string(),
            same_host: true,
            ..Scope::default()
        };
        assert!(scope.allows("example.org", &canon("https://www.example.org/a")));
        assert!(!scope.allows("example.org", &canon("https://example.org.evil.net/")));
        assert!(!scope.allows("example.org", &canon("https://blog.example.org/")));
    }

    #[test]
    fn mime_policy_table() {
        let scope = Scope::default();
        assert!(scope.allows_mime("text/html"));
        assert!(scope.allows_mime("image/png"));
        assert!(!scope.allows_mime("video/mp4"));
        assert!(!scope.allows_mime("application/zip"));
    }

    #[test]
    fn glob_handles_common_patterns() {
        assert!(glob_match("*/docs/*", "https://a.example/docs/x"));
        assert!(glob_match(
            "https://a.example/?q=*",
            "https://a.example/?q=1"
        ));
        assert!(glob_match("a?c", "abc"));
        assert!(glob_match("a[0-9]c", "a5c"));
        assert!(!glob_match("a[!0-9]c", "a5c"));
        assert!(!glob_match("*/docs/*", "https://a.example/blog/x"));
    }
}
