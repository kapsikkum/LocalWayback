//! EPUB chapter list and plain text extracted from the OPF spine.

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;
use serde_json::{Value, json};

use crate::config::{ArchiveLimits, PreviewConfig};
use crate::error::{PreviewError, Result};
use crate::input::StagedInput;
use crate::kind::Kind;
use crate::service::{DerivativeRecord, PreviewRequest, Previewer};

use super::util::{extension_in, new_record, write_text};

const CHAPTER_LIMIT: usize = 1024 * 1024;
const TOTAL_TEXT_LIMIT: usize = 4 * 1024 * 1024;
const MAX_CHAPTERS: usize = 500;

pub(crate) struct EpubPreviewer {
    config: Arc<PreviewConfig>,
}

impl EpubPreviewer {
    pub(crate) fn new(config: Arc<PreviewConfig>) -> Self {
        Self { config }
    }
}

#[derive(Debug, Serialize)]
struct Chapter {
    title: String,
    href: String,
    text: String,
    truncated: bool,
}

#[async_trait]
impl Previewer for EpubPreviewer {
    fn id(&self) -> &'static str {
        "epub"
    }

    fn supports(&self, req: &PreviewRequest<'_>) -> bool {
        req.mime == "application/epub+zip"
            || extension_in(req.filename, &["epub"])
            || (req.media_kind == "document"
                && req
                    .filename
                    .is_some_and(|name| name.to_ascii_lowercase().ends_with(".epub")))
    }

    fn kinds(&self) -> &'static [Kind] {
        &[Kind::EpubContent]
    }

    async fn render(&self, input: StagedInput) -> Result<Vec<DerivativeRecord>> {
        let path = input.path().to_path_buf();
        let work_dir = input.work_dir().to_path_buf();
        let limits = self.config.archive.clone();
        // Parsing and JSON assembly stay off the async executor.
        let (text, meta) = tokio::task::spawn_blocking(move || -> Result<(String, Value)> {
            let (chapters, notes) = parse_epub(&path, &limits)?;
            let chapter_count = chapters.len();
            let value = json!({
                "chapter_count": chapter_count,
                "chapters": chapters,
                "notes": notes,
            });
            let text = serde_json::to_string_pretty(&value)?;
            let meta = json!({
                "previewer": "epub",
                "chapter_count": chapter_count,
                "notes": notes,
            });
            Ok((text, meta))
        })
        .await
        .map_err(|err| PreviewError::Internal(format!("epub worker panicked: {err}")))??;

        let out = write_text(&work_dir, "epub.json", &text).await?;
        Ok(vec![new_record(
            Kind::EpubContent,
            out,
            "application/json",
            meta,
        )])
    }
}

fn parse_epub(path: &Path, limits: &ArchiveLimits) -> Result<(Vec<Chapter>, Vec<String>)> {
    let file = std::fs::File::open(path)?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|err| PreviewError::Epub(err.to_string()))?;
    if archive.len() > limits.max_entries {
        return Err(PreviewError::ArchiveBomb(format!(
            "epub has {} entries, limit is {}",
            archive.len(),
            limits.max_entries
        )));
    }

    let mut notes = Vec::new();
    let container = read_entry(&mut archive, "META-INF/container.xml", 1024 * 1024)
        .map_err(|err| PreviewError::Epub(format!("missing container.xml: {err}")))?;
    let container_doc = roxmltree::Document::parse(&container)
        .map_err(|err| PreviewError::Epub(format!("container.xml is invalid: {err}")))?;
    let rootfile = container_doc
        .descendants()
        .find(|node| node.has_tag_name("rootfile"))
        .and_then(|node| node.attribute("full-path"))
        .ok_or_else(|| PreviewError::Epub("container.xml has no rootfile".into()))?
        .to_string();

    let opf = read_entry(&mut archive, &rootfile, 1024 * 1024)
        .map_err(|err| PreviewError::Epub(format!("cannot read OPF {rootfile:?}: {err}")))?;
    let opf_doc = roxmltree::Document::parse(&opf)
        .map_err(|err| PreviewError::Epub(format!("OPF is invalid: {err}")))?;

    let mut manifest: HashMap<String, (String, String)> = HashMap::new();
    for item in opf_doc
        .descendants()
        .filter(|node| node.has_tag_name("item"))
    {
        let (Some(id), Some(href)) = (item.attribute("id"), item.attribute("href")) else {
            continue;
        };
        manifest.insert(
            id.to_string(),
            (
                href.to_string(),
                item.attribute("media-type").unwrap_or("").to_string(),
            ),
        );
    }

    let mut spine = Vec::new();
    for itemref in opf_doc
        .descendants()
        .filter(|node| node.has_tag_name("itemref"))
    {
        if let Some(idref) = itemref.attribute("idref") {
            spine.push(idref.to_string());
        }
    }
    if spine.is_empty() {
        spine.extend(manifest.keys().cloned());
    }

    let base_dir = rootfile.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");
    let mut chapters = Vec::new();
    let mut total = 0usize;
    for idref in spine.into_iter().take(MAX_CHAPTERS) {
        let Some((href, media_type)) = manifest.get(&idref) else {
            notes.push(format!("spine item {idref:?} is missing from the manifest"));
            continue;
        };
        if !media_type.contains("html") {
            notes.push(format!(
                "skipped non-HTML spine item {href:?} ({media_type})"
            ));
            continue;
        }
        let Some(entry_path) = resolve_href(base_dir, href) else {
            notes.push(format!("skipped unsafe spine href {href:?}"));
            continue;
        };
        let raw = match read_entry(&mut archive, &entry_path, CHAPTER_LIMIT) {
            Ok(raw) => raw,
            Err(err) => {
                notes.push(format!("cannot read chapter {entry_path:?}: {err}"));
                continue;
            }
        };
        let truncated = raw.len() >= CHAPTER_LIMIT;
        let title = extract_title(&raw).unwrap_or_else(|| {
            entry_path
                .rsplit('/')
                .next()
                .unwrap_or("chapter")
                .to_string()
        });
        let (mut text, cut) = html_to_text(&raw, CHAPTER_LIMIT.min(TOTAL_TEXT_LIMIT - total));
        total = total.saturating_add(text.len());
        if cut {
            text.push_str("\n[chapter truncated]");
        }
        chapters.push(Chapter {
            title,
            href: entry_path,
            text,
            truncated: truncated || cut,
        });
        if total >= TOTAL_TEXT_LIMIT {
            notes.push("total text limit reached".to_string());
            break;
        }
    }

    if chapters.is_empty() {
        return Err(PreviewError::Epub(
            "no readable XHTML chapters in the spine".into(),
        ));
    }
    Ok((chapters, notes))
}

fn read_entry<R: Read + std::io::Seek>(
    archive: &mut zip::ZipArchive<R>,
    name: &str,
    limit: usize,
) -> std::result::Result<String, String> {
    let entry = archive.by_name(name).map_err(|err| err.to_string())?;
    let mut bytes = Vec::new();
    entry
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| err.to_string())?;
    if bytes.len() > limit {
        bytes.truncate(limit);
        while !bytes.is_empty() && std::str::from_utf8(&bytes).is_err() {
            bytes.pop();
        }
    }
    Ok(String::from_utf8_lossy(&bytes).to_string())
}

fn resolve_href(base_dir: &str, href: &str) -> Option<String> {
    if href.is_empty() || href.contains('\\') || href.starts_with('/') || href.contains("://") {
        return None;
    }
    let decoded = percent_decode(href);
    let mut parts: Vec<&str> = if base_dir.is_empty() {
        Vec::new()
    } else {
        base_dir.split('/').collect()
    };
    for part in decoded.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other if other.contains('\0') => return None,
            other => parts.push(other),
        }
    }
    let path = parts.join("/");
    if path.is_empty() { None } else { Some(path) }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = &bytes[i + 1..i + 3];
            if let Ok(hex) = std::str::from_utf8(hex)
                && let Ok(value) = u8::from_str_radix(hex, 16)
            {
                out.push(value);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn extract_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    for tag in ["title", "h1", "h2"] {
        let Some(open) = lower.find(&format!("<{tag}")) else {
            continue;
        };
        let Some(offset) = lower[open..].find('>') else {
            continue;
        };
        let content_start = open + offset + 1;
        let Some(close) = lower[content_start..].find(&format!("</{tag}")) else {
            continue;
        };
        let close = content_start + close;
        let (text, _) = html_to_text(&html[content_start..close], 512);
        let text = text.trim();
        if !text.is_empty() {
            return Some(text.to_string());
        }
    }
    None
}

/// Strip markup, script/style bodies and collapse whitespace. The result is
/// plain text, never HTML: it is safe to embed in JSON.
fn html_to_text(html: &str, limit: usize) -> (String, bool) {
    let mut stripped = html.to_string();
    for tag in ["script", "style"] {
        stripped = strip_block(&stripped, tag);
    }

    let mut out = String::with_capacity(stripped.len().min(limit));
    let mut in_tag = false;
    let mut last_space = false;
    for ch in stripped.chars() {
        if out.len() >= limit {
            break;
        }
        if in_tag {
            if ch == '>' {
                in_tag = false;
                last_space = false;
            }
            continue;
        }
        match ch {
            '<' => {
                in_tag = true;
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            '>' => {}
            '&' => {
                // Entities are decoded after tag removal so escaped markup can
                // never turn back into tags.
                out.push('&');
            }
            c if c.is_whitespace() => {
                if !last_space {
                    out.push(if c == '\n' { '\n' } else { ' ' });
                    last_space = true;
                }
            }
            c => {
                out.push(c);
                last_space = false;
            }
        }
    }

    let mut decoded = out
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    decoded = collapse_newlines(&decoded);
    let (trimmed, cut) = super::util::truncate_utf8(decoded.trim(), limit);
    (trimmed.to_string(), cut)
}

fn strip_block(html: &str, tag: &str) -> String {
    let mut out = html.to_string();
    loop {
        let lower = out.to_ascii_lowercase();
        let Some(open) = lower.find(&format!("<{tag}")) else {
            break;
        };
        let Some(close_rel) = lower[open..].find(&format!("</{tag}")) else {
            out.truncate(open);
            break;
        };
        let close = open + close_rel;
        let Some(close_end) = lower[close..].find('>') else {
            out.truncate(open);
            break;
        };
        out.replace_range(open..close + close_end + 1, "");
    }
    out
}

fn collapse_newlines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut newlines = 0;
    for ch in text.chars() {
        if ch == '\n' {
            newlines += 1;
            if newlines <= 2 {
                out.push('\n');
            }
        } else {
            newlines = 0;
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markup_is_stripped_and_entities_decoded() {
        let (text, _) = html_to_text(
            "<h1>Title</h1><script>alert(1)</script><p>a &amp; b &lt; c</p>",
            1024,
        );
        assert!(text.contains("Title"));
        assert!(text.contains("a & b < c"));
        assert!(!text.contains("alert"));
    }

    #[test]
    fn href_resolution_stays_inside_the_book() {
        assert_eq!(
            resolve_href("OEBPS", "ch1.xhtml").as_deref(),
            Some("OEBPS/ch1.xhtml")
        );
        assert_eq!(
            resolve_href("OEBPS/text", "../styles/a.css").as_deref(),
            Some("OEBPS/styles/a.css")
        );
        assert_eq!(resolve_href("OEBPS", "../../escape.xhtml"), None);
        assert_eq!(resolve_href("OEBPS", "/etc/passwd"), None);
    }

    #[test]
    fn percent_decoding() {
        assert_eq!(percent_decode("a%20b.xhtml"), "a b.xhtml");
    }
}
