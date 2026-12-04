//! Capture quality flags (§8.5.6).
//!
//! A flag never suppresses storage: it tells the reader (and later de-dupe
//! work) what kind of bytes this is. `truncated` is a hard fact from the body
//! cap; `soft_404` is a heuristic and stays labelled as such.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualityFlags {
    pub truncated: bool,
    pub empty_body: bool,
    pub soft_404: bool,
    pub error_page: bool,
    /// Set when the text is near-identical to the previous capture.
    pub low_delta: bool,
}

impl QualityFlags {
    pub fn labels(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.truncated {
            out.push("truncated");
        }
        if self.empty_body {
            out.push("empty_body");
        }
        if self.soft_404 {
            out.push("soft_404");
        }
        if self.error_page {
            out.push("error_page");
        }
        if self.low_delta {
            out.push("low_delta");
        }
        out
    }
}

/// Evaluate a response body. `status` is the final HTTP status.
pub fn evaluate(status: i64, mime: Option<&str>, body: &[u8], truncated: bool) -> QualityFlags {
    let mut flags = QualityFlags {
        truncated,
        empty_body: body.is_empty(),
        ..QualityFlags::default()
    };
    let is_html = mime
        .map(|mime| mime.eq_ignore_ascii_case("text/html") || mime.starts_with("application/xhtml"))
        .unwrap_or(false);
    if is_html && status == 200 && body.len() < 2 * 1024 {
        let text = String::from_utf8_lossy(body).to_ascii_lowercase();
        flags.soft_404 = looks_soft_404(&text);
        flags.error_page = looks_error(&text);
    }
    flags
}

fn looks_soft_404(text: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "page not found",
        "404 not found",
        "not found",
        "does not exist",
        "no longer available",
        "page doesn't exist",
    ];
    NEEDLES.iter().any(|needle| text.contains(needle))
}

fn looks_error(text: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "500 internal server error",
        "internal server error",
        "service temporarily unavailable",
        "bad gateway",
        "application error",
    ];
    NEEDLES.iter().any(|needle| text.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quality_flag_table() {
        let flags = evaluate(200, Some("text/html"), b"<h1>Page not found</h1>", false);
        assert!(flags.soft_404);
        assert!(!flags.truncated);

        let flags = evaluate(
            200,
            Some("text/html"),
            b"<h1>500 Internal Server Error</h1>",
            false,
        );
        assert!(flags.error_page);

        let flags = evaluate(200, Some("text/html"), b"<h1>Hello</h1>", true);
        assert!(flags.truncated);
        assert_eq!(flags.labels(), vec!["truncated"]);

        let flags = evaluate(200, Some("image/png"), &[], false);
        assert!(flags.empty_body);
        assert!(!flags.soft_404);
    }
}
