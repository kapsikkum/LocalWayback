//! Plain-text and source-code previews with HTML-escaped highlighting.

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{Value, json};
use syntect::easy::HighlightLines;
use syntect::highlighting::{Style, Theme, ThemeSet};
use syntect::parsing::SyntaxSet;
use syntect::util::LinesWithEndings;

use crate::config::PreviewConfig;
use crate::error::{PreviewError, Result};
use crate::input::StagedInput;
use crate::kind::Kind;
use crate::service::{DerivativeRecord, PreviewRequest, Previewer};

use super::util::{
    escape_html, extension_in, mime_starts_with, new_record, read_text_limited, truncate_utf8,
    write_text,
};

/// Highlight at most this much input. The rest of the display text is escaped
/// without syntax markup. This bounds the worst case for a large source file.
const HIGHLIGHT_CAP_BYTES: usize = 256 * 1024;

/// Wall-clock budget for the highlighting loop. Checked between lines inside
/// the blocking task. On expiry the partial span output is discarded and the
/// plain escaped text is returned instead.
const HIGHLIGHT_BUDGET: Duration = Duration::from_secs(2);

pub(crate) struct TextPreviewer {
    config: Arc<PreviewConfig>,
}

impl TextPreviewer {
    pub(crate) fn new(config: Arc<PreviewConfig>) -> Self {
        Self { config }
    }
}

fn syntaxes() -> &'static SyntaxSet {
    static SYNTAXES: OnceLock<SyntaxSet> = OnceLock::new();
    SYNTAXES.get_or_init(SyntaxSet::load_defaults_newlines)
}

fn themes() -> &'static ThemeSet {
    static THEMES: OnceLock<ThemeSet> = OnceLock::new();
    THEMES.get_or_init(ThemeSet::load_defaults)
}

fn theme() -> Option<&'static Theme> {
    themes()
        .themes
        .get("base16-ocean.dark")
        .or_else(|| themes().themes.values().next())
}

#[async_trait]
impl Previewer for TextPreviewer {
    fn id(&self) -> &'static str {
        "text"
    }

    fn supports(&self, req: &PreviewRequest<'_>) -> bool {
        if mime_starts_with(req.mime, "text/markdown") {
            return false;
        }
        if req.media_kind == "text" || req.media_kind == "code" {
            return true;
        }
        if mime_starts_with(req.mime, "text/") {
            return true;
        }
        if matches!(
            req.mime,
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/x-javascript"
                | "application/x-sh"
                | "application/x-httpd-php"
                | "application/toml"
                | "application/yaml"
        ) {
            return true;
        }
        extension_in(
            req.filename,
            &[
                "rs", "toml", "json", "yaml", "yml", "js", "mjs", "cjs", "ts", "tsx", "jsx", "py",
                "go", "c", "h", "cc", "cpp", "hpp", "java", "kt", "rb", "sh", "bash", "zsh",
                "fish", "sql", "css", "scss", "html", "htm", "xml", "ini", "cfg", "conf", "nix",
                "lock", "csv", "tsv", "log", "diff", "patch", "lua", "php", "swift", "scala",
            ],
        )
    }

    fn kinds(&self) -> &'static [Kind] {
        &[Kind::TextHighlight]
    }

    async fn render(&self, input: StagedInput) -> Result<Vec<DerivativeRecord>> {
        let limit = self.config.text_limit_bytes;
        let (text, truncated) = read_text_limited(input.path(), limit).await?;
        let language = language_hint(&input);
        let work_dir = input.work_dir().to_path_buf();

        // Highlighting, HTML assembly and escaping are CPU-bound. Keep them off
        // the async executor entirely, including the budget check.
        let rendered = tokio::task::spawn_blocking(move || {
            render_text_preview(text, language.as_deref(), truncated, limit)
        })
        .await
        .map_err(|err| PreviewError::Internal(format!("text worker panicked: {err}")))??;

        let path = write_text(&work_dir, "text.html", &rendered.document).await?;
        let mut record = new_record(Kind::TextHighlight, path, "text/html", rendered.meta);
        record.text = Some(rendered.text);
        Ok(vec![record])
    }
}

struct TextRender {
    document: String,
    text: String,
    meta: Value,
}

fn render_text_preview(
    text: String,
    hint: Option<&str>,
    truncated: bool,
    limit: usize,
) -> Result<TextRender> {
    let highlighted = highlight(&text, hint)?;

    let mut document = String::with_capacity(highlighted.html.len() + 512);
    document.push_str("<!doctype html><html><head><meta charset=\"utf-8\"><style>");
    document.push_str(PRE_CSS);
    document.push_str("</style></head><body><pre class=\"lw-code\"><code>");
    document.push_str(&highlighted.html);
    document.push_str("</code></pre>");
    if truncated {
        document.push_str(&format!(
            "<p class=\"lw-truncated\">Preview truncated at {} bytes.</p>",
            limit
        ));
    }
    document.push_str("</body></html>");

    let meta = json!({
        "previewer": "text",
        "language": highlighted.language,
        "truncated": truncated,
        "bytes": text.len(),
        "lines": text.lines().count(),
        "highlighted": highlighted.highlighted,
        "highlight_timeout": highlighted.timed_out,
        "highlight_capped": highlighted.capped,
        "highlight_bytes": highlighted.source_bytes,
        "highlight_budget_ms": HIGHLIGHT_BUDGET.as_millis() as u64,
        "highlight_cap_bytes": HIGHLIGHT_CAP_BYTES,
    });
    Ok(TextRender {
        document,
        text,
        meta,
    })
}

struct Highlighted {
    html: String,
    language: Option<String>,
    highlighted: bool,
    timed_out: bool,
    capped: bool,
    source_bytes: usize,
}

/// Render `text` as highlighted HTML.
///
/// Only the first [`HIGHLIGHT_CAP_BYTES`] are parsed/highlighted. Every input
/// fragment is escaped *before* it is wrapped in a span, so no input byte can
/// ever become markup. The loop checks [`HIGHLIGHT_BUDGET`] between lines and
/// falls back to escaped plain text when it expires.
fn highlight(text: &str, hint: Option<&str>) -> Result<Highlighted> {
    let started = Instant::now();
    let (source, capped) = truncate_utf8(text, HIGHLIGHT_CAP_BYTES);
    let set = syntaxes();
    let syntax = hint
        .and_then(|ext| set.find_syntax_by_extension(ext))
        .or_else(|| {
            source
                .lines()
                .next()
                .and_then(|line| set.find_syntax_by_first_line(line))
        })
        .filter(|syntax| !syntax.name.eq_ignore_ascii_case("Plain Text"));

    let Some(syntax) = syntax else {
        return Ok(plain(text, None, false, capped, source.len()));
    };
    let Some(theme) = theme() else {
        return Ok(plain(text, None, false, capped, source.len()));
    };

    let language = Some(syntax.name.clone());
    let mut highlighter = HighlightLines::new(syntax, theme);
    let mut out = String::with_capacity(source.len() + source.len() / 2);
    for line in LinesWithEndings::from(source) {
        if started.elapsed() >= HIGHLIGHT_BUDGET {
            return Ok(plain(text, language, true, capped, source.len()));
        }
        let ranges = highlighter
            .highlight_line(line, set)
            .map_err(|err| PreviewError::InvalidText(err.to_string()))?;
        for (style, piece) in ranges {
            push_span(&mut out, style, piece);
        }
    }

    if capped {
        // The display still contains the whole (already capped at 1 MiB) text;
        // only the syntax pass stops at the highlight cap.
        out.push_str(&escape_html(&text[source.len()..]));
    }

    Ok(Highlighted {
        html: out,
        language,
        highlighted: true,
        timed_out: false,
        capped,
        source_bytes: source.len(),
    })
}

fn plain(
    text: &str,
    language: Option<String>,
    timed_out: bool,
    capped: bool,
    source_bytes: usize,
) -> Highlighted {
    Highlighted {
        html: escape_html(text),
        language,
        highlighted: false,
        timed_out,
        capped,
        source_bytes,
    }
}

fn push_span(out: &mut String, style: Style, piece: &str) {
    if piece.is_empty() {
        return;
    }
    let color = style.foreground;
    out.push_str("<span style=\"color:#");
    out.push_str(&format!("{:02x}{:02x}{:02x}", color.r, color.g, color.b));
    if color.a < 255 {
        out.push_str(&format!(";opacity:{:.2}", f32::from(color.a) / 255.0));
    }
    out.push_str("\">");
    out.push_str(&escape_html(piece));
    out.push_str("</span>");
}

fn language_hint(input: &StagedInput) -> Option<String> {
    if let Some(ext) = input.extension() {
        return Some(ext);
    }
    let mime = input
        .mime()
        .split(';')
        .next()
        .unwrap_or(input.mime())
        .trim();
    mime.strip_prefix("text/x-")
        .or_else(|| mime.strip_prefix("application/x-"))
        .map(|rest| rest.to_ascii_lowercase())
}

const PRE_CSS: &str = "html,body{margin:0;padding:0;background:#2b303b}\
body{padding:.75rem}pre.lw-code{margin:0;overflow:auto;background:#2b303b;color:#c0c5ce;\
font:12px/1.45 ui-monospace,SFMono-Regular,Menlo,monospace;white-space:pre}\
code{font-family:inherit}.lw-truncated{margin:.75rem 0 0;color:#d08770;font:12px system-ui,sans-serif}";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_language_has_no_spans() {
        let result =
            highlight("<script>alert(1)</script>", Some("nope-unknown")).expect("highlight");
        assert_eq!(result.language, None);
        assert!(!result.highlighted);
        assert!(result.html.starts_with("&lt;script&gt;"));
        assert!(!result.html.contains("<span"));
        assert!(!result.html.contains("<script"));
    }

    #[test]
    fn known_language_is_escaped_before_wrapping() {
        let result =
            highlight("fn main() { println!(\"<script>\"); }", Some("rs")).expect("highlight");
        assert!(result.language.is_some());
        assert!(result.highlighted);
        assert!(result.html.contains("<span"));
        // The payload must be escaped inside the spans, never raw.
        assert!(!result.html.contains("<script>"));
        assert!(result.html.contains("&lt;script&gt;"));
        assert!(result.html.contains("&quot;"));
    }
}
