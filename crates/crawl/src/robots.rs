//! robots.txt parsing and matching (RFC 9309, longest match).
//!
//! The cache lives in `crawl_hosts` (ETag, 24 h TTL). Parsing is pure so the
//! frontier can decide "may I fetch this?" without I/O once the cache is warm.

use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub allow: bool,
    pub path: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Robots {
    pub rules: Vec<Rule>,
    pub crawl_delay_ms: Option<u64>,
    pub sitemaps: Vec<String>,
    /// `true` for a 404 (allow all) and for an empty body.
    pub allow_all: bool,
}

impl Robots {
    /// A robots.txt that permits everything (404, empty, unparsable).
    pub fn allow_all() -> Self {
        Self {
            rules: Vec::new(),
            crawl_delay_ms: None,
            sitemaps: Vec::new(),
            allow_all: true,
        }
    }

    pub fn parse(body: &str, user_agent: &str) -> Self {
        let product = user_agent
            .split(['/', ' '])
            .next()
            .unwrap_or(user_agent)
            .to_ascii_lowercase();
        let groups = parse_groups(body);

        // Pick the most specific group: an exact token match beats `*`.
        let mut best: Option<(u8, &Group)> = None;
        for group in &groups {
            let score = group.agents.iter().fold(0u8, |score, agent| {
                let agent = agent.trim().to_ascii_lowercase();
                if agent.is_empty() {
                    score
                } else if agent == "*" {
                    score.max(1)
                } else if product.contains(&agent) || agent.contains(&product) {
                    score.max(2)
                } else {
                    score
                }
            });
            if score > 0 {
                match best {
                    Some((best_score, _)) if best_score >= score => {}
                    _ => best = Some((score, group)),
                }
            }
        }

        let Some((_, group)) = best else {
            return Self::allow_all();
        };
        Self {
            rules: group.rules.clone(),
            crawl_delay_ms: group.crawl_delay_ms,
            sitemaps: group.sitemaps.clone(),
            allow_all: false,
        }
    }

    /// Longest-match decision for a path plus query.
    pub fn allowed(&self, path_and_query: &str) -> bool {
        if self.allow_all || self.rules.is_empty() {
            return true;
        }
        let path = if path_and_query.starts_with('/') {
            path_and_query.to_string()
        } else {
            format!("/{path_and_query}")
        };
        let mut best: Option<(usize, bool)> = None;
        for rule in &self.rules {
            let Some(length) = robots_match(&rule.path, &path) else {
                continue;
            };
            match best {
                Some((best_len, best_allow))
                    if best_len > length || (best_len == length && best_allow) => {}
                _ => best = Some((length, rule.allow)),
            }
        }
        best.map(|(_, allow)| allow).unwrap_or(true)
    }

    pub fn crawl_delay(&self) -> Option<Duration> {
        self.crawl_delay_ms.map(Duration::from_millis)
    }

    pub fn sitemaps(&self) -> &[String] {
        &self.sitemaps
    }
}

#[derive(Debug, Default)]
struct Group {
    agents: Vec<String>,
    rules: Vec<Rule>,
    crawl_delay_ms: Option<u64>,
    sitemaps: Vec<String>,
}

fn parse_groups(body: &str) -> Vec<Group> {
    let mut groups = Vec::new();
    let mut current = Group::default();
    let mut saw_directive = false;

    let flush = |groups: &mut Vec<Group>, current: &mut Group| {
        if !current.agents.is_empty() {
            groups.push(Group {
                agents: current.agents.clone(),
                rules: current.rules.clone(),
                crawl_delay_ms: current.crawl_delay_ms,
                sitemaps: current.sitemaps.clone(),
            });
        }
        *current = Group::default();
    };

    for raw in body.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let Some((field, value)) = line.split_once(':') else {
            continue;
        };
        let field = field.trim().to_ascii_lowercase();
        let value = value.trim();
        match field.as_str() {
            "user-agent" => {
                if saw_directive {
                    flush(&mut groups, &mut current);
                    saw_directive = false;
                }
                current.agents.push(value.to_string());
            }
            "allow" => {
                saw_directive = true;
                if !value.is_empty() {
                    current.rules.push(Rule {
                        allow: true,
                        path: value.to_string(),
                    });
                }
            }
            "disallow" => {
                saw_directive = true;
                // An empty `Disallow:` permits everything.
                if !value.is_empty() {
                    current.rules.push(Rule {
                        allow: false,
                        path: value.to_string(),
                    });
                }
            }
            "crawl-delay" => {
                saw_directive = true;
                if let Ok(seconds) = value.parse::<f64>()
                    && seconds.is_finite()
                    && seconds >= 0.0
                {
                    current.crawl_delay_ms = Some((seconds * 1000.0).round() as u64);
                }
            }
            "sitemap" => {
                saw_directive = true;
                if !value.is_empty() {
                    current.sitemaps.push(value.to_string());
                }
            }
            _ => {}
        }
    }
    flush(&mut groups, &mut current);
    groups
}

/// Match a robots pattern against a path. Returns the matched prefix length
/// (used for longest-match precedence), or `None`.
fn robots_match(pattern: &str, path: &str) -> Option<usize> {
    let anchored = pattern.ends_with('$');
    let pattern = if anchored {
        pattern.trim_end_matches('$')
    } else {
        pattern
    };
    if pattern.is_empty() {
        return None;
    }
    if !pattern.contains('*') {
        return path.starts_with(pattern).then_some(pattern.len());
    }

    // Simple wildcard prefix match; report the number of *path* chars covered.
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut position = 0usize;
    for (index, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if index == 0 {
            if !path.starts_with(part) {
                return None;
            }
            position = part.len();
        } else {
            let rest = &path[position..];
            let found = rest.find(part)?;
            position += found + part.len();
        }
    }
    if anchored && position != path.len() {
        return None;
    }
    Some(position)
}

#[cfg(test)]
mod tests {
    use super::*;

    const UA: &str = "LocalWayback/0.4.0 (+https://example.org/contact)";

    #[test]
    fn longest_match_wins_and_allow_wins_ties() {
        let robots = Robots::parse(
            "User-agent: *\nDisallow: /private\nAllow: /private/public\n",
            UA,
        );
        assert!(robots.allowed("/private/public/page"));
        assert!(!robots.allowed("/private/secret"));
        assert!(robots.allowed("/"));

        let tie = Robots::parse("User-agent: *\nDisallow: /a\nAllow: /a\n", UA);
        assert!(tie.allowed("/a"), "equal-length Allow wins");
    }

    #[test]
    fn wildcards_and_anchors_are_supported() {
        let robots = Robots::parse(
            "User-agent: *\nDisallow: /*?replytocom=\nDisallow: /private/*.pdf$\n",
            UA,
        );
        assert!(!robots.allowed("/post?replytocom=1"));
        assert!(robots.allowed("/post?page=2"));
        assert!(!robots.allowed("/private/report.pdf"));
        assert!(robots.allowed("/private/report.pdf?download=1"));
    }

    #[test]
    fn crawl_delay_and_sitemap_are_read() {
        let robots = Robots::parse(
            "User-agent: localwayback\nCrawl-delay: 5\nDisallow: /slow\nSitemap: https://example.org/sitemap.xml\n",
            UA,
        );
        assert_eq!(robots.crawl_delay(), Some(Duration::from_secs(5)));
        assert_eq!(
            robots.sitemaps(),
            ["https://example.org/sitemap.xml".to_string()].as_slice()
        );
        assert!(!robots.allowed("/slow/x"));
    }

    #[test]
    fn specific_group_beats_star() {
        let robots = Robots::parse(
            "User-agent: *\nDisallow: /\n\nUser-agent: localwayback\nDisallow: /only-this\n",
            UA,
        );
        assert!(robots.allowed("/anything-else"));
        assert!(!robots.allowed("/only-this"));
    }

    #[test]
    fn empty_disallow_allows_everything() {
        let robots = Robots::parse("User-agent: *\nDisallow:\n", UA);
        assert!(robots.allowed("/anything"));
        assert!(!robots.allow_all || robots.rules.is_empty());
    }
}
