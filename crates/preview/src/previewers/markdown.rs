//! Markdown rendering with sanitisation.

use std::sync::Arc;

use async_trait::async_trait;
use pulldown_cmark::{Options, Parser, html};
use serde_json::json;
use tokio::io::AsyncReadExt;

use crate::config::PreviewConfig;
use crate::error::{PreviewError, Result};
use crate::input::StagedInput;
use crate::kind::Kind;
use crate::service::{DerivativeRecord, PreviewRequest, Previewer};

use super::util::{escape_html, mime_starts_with, new_record, read_text_limited, write_text};

pub(crate) struct MarkdownPreviewer {
    config: Arc<PreviewConfig>,
}

impl MarkdownPreviewer {
    pub(crate) fn new(config: Arc<PreviewConfig>) -> Self {
        Self { config }
    }
}

#[async_trait]
impl Previewer for MarkdownPreviewer {
    fn id(&self) -> &'static str {
        "markdown"
    }

    fn supports(&self, req: &PreviewRequest<'_>) -> bool {
        mime_starts_with(req.mime, "text/markdown")
            || (req.filename.is_some_and(|name| {
                std::path::Path::new(name)
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| {
                        matches!(
                            ext.to_ascii_lowercase().as_str(),
                            "md" | "markdown" | "mdown" | "mkd"
                        )
                    })
            }))
    }

    fn kinds(&self) -> &'static [Kind] {
        &[Kind::MarkdownHtml]
    }

    async fn render(&self, input: StagedInput) -> Result<Vec<DerivativeRecord>> {
        let limit = self.config.text_limit_bytes;
        let (text, truncated) = match read_text_limited(input.path(), limit).await {
            Ok(value) => value,
            Err(_) => {
                // Raw text fallback: invalid UTF-8 still gets a safe, escaped
                // representation instead of an error record. Read is bounded.
                let file = tokio::fs::File::open(input.path()).await?;
                let mut bytes = Vec::new();
                file.take(limit as u64).read_to_end(&mut bytes).await?;
                (
                    String::from_utf8_lossy(&bytes).to_string(),
                    bytes.len() >= limit,
                )
            }
        };

        let work_dir = input.work_dir().to_path_buf();
        // Parsing, HTML generation and sanitisation are CPU-bound; keep them
        // off the async executor.
        let (document, source_bytes, truncated) =
            tokio::task::spawn_blocking(move || render_markdown(text, truncated, limit))
                .await
                .map_err(|err| {
                    PreviewError::Internal(format!("markdown worker panicked: {err}"))
                })?;

        let path = write_text(&work_dir, "markdown.html", &document).await?;
        let meta = json!({
            "previewer": "markdown",
            "sanitised": true,
            "truncated": truncated,
            "source_bytes": source_bytes,
        });
        Ok(vec![new_record(
            Kind::MarkdownHtml,
            path,
            "text/html",
            meta,
        )])
    }
}

fn render_markdown(text: String, truncated: bool, limit: usize) -> (String, usize, bool) {
    let source_bytes = text.len();
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    options.insert(Options::ENABLE_FOOTNOTES);
    options.insert(Options::ENABLE_SMART_PUNCTUATION);

    let parser = Parser::new_ext(&text, options);
    let mut rendered = String::new();
    html::push_html(&mut rendered, parser);

    let sanitized = ammonia::Builder::default()
        .url_relative(ammonia::UrlRelative::Deny)
        .clean(&rendered)
        .to_string();

    if sanitized.trim().is_empty() && !text.trim().is_empty() {
        // Defensive fallback: something ate the whole document.
        rendered = format!("<pre>{}</pre>", escape_html(&text));
    } else {
        rendered = sanitized;
    }

    let body = if truncated {
        format!(
            "{rendered}<p class=\"lw-truncated\">Preview truncated at {} bytes.</p>",
            limit
        )
    } else {
        rendered
    };

    let document = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><style>{}</style></head>\
         <body><article class=\"lw-markdown\">{body}</article></body></html>",
        MARKDOWN_CSS
    );
    (document, source_bytes, truncated || source_bytes > limit)
}

const MARKDOWN_CSS: &str = "body{margin:0;padding:1rem;font:14px/1.5 system-ui,sans-serif;color:#1f2328;background:#fff}\
pre{overflow:auto;padding:.75rem;background:#f6f8fa;border-radius:6px}\
code{font-family:ui-monospace,SFMono-Regular,Menlo,monospace}\
table{border-collapse:collapse}td,th{border:1px solid #d0d7de;padding:.3rem .6rem}\
blockquote{margin:0;padding-left:1rem;border-left:3px solid #d0d7de;color:#57606a}\
img{max-width:100%}a{color:#0969da}\
@media (prefers-color-scheme:dark){body{color:#e6edf3;background:#0d1117}\
pre{background:#161b22}blockquote{color:#8b949e;border-color:#30363d}\
td,th{border-color:#30363d}a{color:#58a6ff}}";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_are_removed_by_ammonia() {
        let rendered = "<p>ok</p><script>alert('x')</script><a href=\"javascript:alert(1)\">x</a>";
        let clean = ammonia::Builder::default()
            .url_relative(ammonia::UrlRelative::Deny)
            .clean(rendered)
            .to_string();
        assert!(!clean.contains("<script"));
        assert!(!clean.contains("javascript:"));
        assert!(clean.contains("ok"));
    }

    #[tokio::test]
    async fn renders_and_sanitises_markdown() {
        let dir = tempfile::tempdir().expect("tempdir");
        let input_path = dir.path().join("input.md");
        tokio::fs::write(&input_path, "# Title\n\n<script>alert(1)</script>\n")
            .await
            .expect("write");
        let work = dir.path().join("work");
        tokio::fs::create_dir_all(&work).await.expect("workdir");
        let keeper = Arc::new(crate::input::TempKeeper::new(
            tempfile::tempdir_in(&work).expect("temp"),
        ));
        let input = StagedInput::new(
            input_path,
            work,
            30,
            "a".repeat(64),
            "text/markdown".into(),
            "text".into(),
            Some("note.md".into()),
            keeper,
        );
        let previewer =
            MarkdownPreviewer::new(Arc::new(PreviewConfig::new(dir.path().join("derived"))));
        let records = previewer.render(input).await.expect("render");
        assert_eq!(records.len(), 1);
        let html = tokio::fs::read_to_string(&records[0].path)
            .await
            .expect("read");
        assert!(html.contains("<h1>Title</h1>"));
        assert!(!html.contains("<script"));
    }
}
