//! Server-side theme resolution.
//!
//! Order: `?theme=` override → `lw_theme` cookie → light. The system preference
//! is applied by `static/theme.js` before first paint when no cookie exists, so
//! the server can stay honest and JS-free for the default.

use axum::http::HeaderMap;
use axum::http::header::COOKIE;

pub const COOKIE_NAME: &str = "lw_theme";

pub fn resolve(headers: &HeaderMap, requested: Option<&str>) -> &'static str {
    if let Some(value) = requested {
        match value {
            "dark" => return "dark",
            "light" => return "light",
            _ => {}
        }
    }
    match cookie_choice(headers) {
        Some("dark") => "dark",
        _ => "light",
    }
}

/// The stored preference, which may be `system`.
pub fn resolve_choice(headers: &HeaderMap) -> &'static str {
    cookie_choice(headers).unwrap_or("system")
}

fn cookie_choice(headers: &HeaderMap) -> Option<&'static str> {
    let raw = headers.get(COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        let mut it = part.trim().splitn(2, '=');
        if it.next()? != COOKIE_NAME {
            continue;
        }
        return match it.next()? {
            "dark" => Some("dark"),
            "light" => Some("light"),
            "system" => Some("system"),
            _ => None,
        };
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(cookie: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(COOKIE, HeaderValue::from_str(cookie).unwrap());
        h
    }

    #[test]
    fn requested_override_wins() {
        assert_eq!(resolve(&headers("lw_theme=dark"), Some("light")), "light");
        assert_eq!(resolve(&headers("lw_theme=light"), Some("dark")), "dark");
    }

    #[test]
    fn cookie_or_light() {
        assert_eq!(resolve(&HeaderMap::new(), None), "light");
        assert_eq!(resolve(&headers("lw_theme=dark"), None), "dark");
        assert_eq!(resolve(&headers("a=1; lw_theme=light; b=2"), None), "light");
        assert_eq!(resolve(&headers("lw_theme=bogus"), None), "light");
        assert_eq!(resolve(&headers("lw_theme=system"), None), "light");
    }

    #[test]
    fn stored_choice_can_be_system() {
        assert_eq!(resolve_choice(&HeaderMap::new()), "system");
        assert_eq!(resolve_choice(&headers("lw_theme=dark")), "dark");
        assert_eq!(resolve_choice(&headers("lw_theme=system")), "system");
        assert_eq!(resolve_choice(&headers("lw_theme=bogus")), "system");
    }
}
