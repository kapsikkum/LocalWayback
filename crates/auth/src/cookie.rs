//! Cookie parsing and `Set-Cookie` construction.

use axum::http::{HeaderMap, header};

use crate::session::{CSRF_COOKIE, SESSION_COOKIE};

/// Read one cookie value from a request.
pub fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let header = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in header.split(';') {
        let part = part.trim();
        if let Some((key, value)) = part.split_once('=')
            && key == name
        {
            return Some(value.to_string());
        }
    }
    None
}

fn base_cookie(name: &str, value: &str, max_age: i64, secure: bool, http_only: bool) -> String {
    let mut cookie = format!("{name}={value}; Path=/; SameSite=Lax; Max-Age={max_age}");
    if http_only {
        cookie.push_str("; HttpOnly");
    }
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// Session cookie. `max_age_secs` is the absolute remaining lifetime.
pub fn session_cookie(value: &str, max_age_secs: i64, secure: bool) -> String {
    base_cookie(SESSION_COOKIE, value, max_age_secs, secure, true)
}

/// Double-submit CSRF cookie. Readable by same-origin scripts so API clients
/// can echo it in `X-CSRF-Token`.
pub fn csrf_cookie(value: &str, max_age_secs: i64, secure: bool) -> String {
    base_cookie(CSRF_COOKIE, value, max_age_secs, secure, false)
}

/// Expire both cookies.
pub fn clear_cookies(secure: bool) -> [String; 2] {
    [
        base_cookie(SESSION_COOKIE, "", 0, secure, true),
        base_cookie(CSRF_COOKIE, "", 0, secure, false),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn reads_a_cookie_between_others() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("lw_theme=dark; lw_session=abc123; other=x"),
        );
        assert_eq!(
            cookie_value(&headers, SESSION_COOKIE).as_deref(),
            Some("abc123")
        );
        assert_eq!(cookie_value(&headers, "missing"), None);
    }

    #[test]
    fn session_cookie_is_httponly_and_secure_when_asked() {
        let cookie = session_cookie("abc", 60, true);
        assert!(cookie.contains("HttpOnly"));
        assert!(cookie.contains("Secure"));
        assert!(cookie.contains("SameSite=Lax"));
        let csrf = csrf_cookie("def", 60, false);
        assert!(!csrf.contains("HttpOnly"));
        assert!(!csrf.contains("Secure"));
        assert_eq!(clear_cookies(false).len(), 2);
    }
}
