//! Small shared helpers for previewers.

use std::path::{Path, PathBuf};

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::error::{PreviewError, Result};
use crate::kind::Kind;
use crate::service::DerivativeRecord;

/// Build a record with zero byte count; the service fills it during commit.
pub(crate) fn new_record(
    kind: Kind,
    path: PathBuf,
    mime: &'static str,
    meta: Value,
) -> DerivativeRecord {
    DerivativeRecord {
        kind,
        path,
        bytes: 0,
        mime,
        width: None,
        height: None,
        text: None,
        meta,
    }
}

/// Write a derivative file inside the staging directory.
pub(crate) async fn write_bytes(dir: &Path, name: &str, bytes: &[u8]) -> Result<PathBuf> {
    let path = dir.join(name);
    let mut file = tokio::fs::File::create(&path).await?;
    file.write_all(bytes).await?;
    file.flush().await?;
    Ok(path)
}

/// Write a text derivative file inside the staging directory.
pub(crate) async fn write_text(dir: &Path, name: &str, text: &str) -> Result<PathBuf> {
    write_bytes(dir, name, text.as_bytes()).await
}

/// Read up to `limit` bytes of UTF-8 text. Returns the text and whether the
/// input was truncated. Invalid UTF-8 is rejected rather than lossily converted.
pub(crate) async fn read_text_limited(path: &Path, limit: usize) -> Result<(String, bool)> {
    let file = tokio::fs::File::open(path).await?;
    let mut buf = Vec::with_capacity(limit.min(64 * 1024));
    let mut reader = file.take(limit as u64 + 8);
    reader.read_to_end(&mut buf).await?;
    let truncated = buf.len() > limit;
    if truncated {
        buf.truncate(limit);
    }

    // Strip a UTF-8 BOM if present.
    if buf.starts_with(&[0xEF, 0xBB, 0xBF]) {
        buf.drain(..3);
    }

    // If truncation split a multibyte character, back off to a boundary.
    if truncated {
        while !buf.is_empty() && std::str::from_utf8(&buf).is_err() {
            buf.pop();
        }
    }

    let text = String::from_utf8(buf).map_err(|_| {
        PreviewError::InvalidText("input is not valid UTF-8 (binary or legacy encoding)".into())
    })?;
    Ok((text, truncated))
}

/// Truncate a string at a byte limit without splitting a character.
pub(crate) fn truncate_utf8(text: &str, limit: usize) -> (&str, bool) {
    if text.len() <= limit {
        return (text, false);
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

/// Escape text for HTML. Applied to every piece of input before it is wrapped
/// in markup.
pub(crate) fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Common MIME family prefix test (ignores parameters and case).
pub(crate) fn mime_starts_with(mime: &str, prefix: &str) -> bool {
    mime.split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase()
        .starts_with(prefix)
}

/// Case-insensitive extension test for a filename.
pub(crate) fn extension_in(filename: Option<&str>, extensions: &[&str]) -> bool {
    filename.is_some_and(|name| {
        std::path::Path::new(name)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                let ext = ext.to_ascii_lowercase();
                extensions.iter().any(|candidate| *candidate == ext)
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_escaping_is_exhaustive() {
        assert_eq!(
            escape_html("<script>alert('x') & \"y\"</script>"),
            "&lt;script&gt;alert(&#39;x&#39;) &amp; &quot;y&quot;&lt;/script&gt;"
        );
    }

    #[test]
    fn truncation_respects_char_boundaries() {
        let text = "aé€𝄞z";
        for limit in 0..text.len() {
            let (part, _) = truncate_utf8(text, limit);
            assert!(text.starts_with(part));
            assert!(std::str::from_utf8(part.as_bytes()).is_ok());
        }
    }
}
