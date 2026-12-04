//! PDF text extraction and page-1 rasterisation through poppler sidecars.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;

use crate::config::PreviewConfig;
use crate::error::{PreviewError, Result};
use crate::input::StagedInput;
use crate::kind::Kind;
use crate::service::{DerivativeRecord, PreviewRequest, Previewer};
use crate::sidecar::{self, SidecarSpec};

use super::util::{new_record, write_text};

pub(crate) struct PdfPreviewer {
    config: Arc<PreviewConfig>,
}

impl PdfPreviewer {
    pub(crate) fn new(config: Arc<PreviewConfig>) -> Self {
        Self { config }
    }

    fn text_tool(&self) -> Option<&Path> {
        self.config.tool(self.config.tools.pdftotext.as_deref())
    }

    fn page_tool(&self) -> Option<&Path> {
        self.config.tool(self.config.tools.pdftoppm.as_deref())
    }
}

#[async_trait]
impl Previewer for PdfPreviewer {
    fn id(&self) -> &'static str {
        "pdf"
    }

    fn supports(&self, req: &PreviewRequest<'_>) -> bool {
        let is_pdf = req.mime == "application/pdf"
            || (req.media_kind == "document"
                && req
                    .filename
                    .is_some_and(|name| name.to_ascii_lowercase().ends_with(".pdf")));
        is_pdf && (self.text_tool().is_some() || self.page_tool().is_some())
    }

    fn kinds(&self) -> &'static [Kind] {
        &[Kind::PdfPage1, Kind::PdfText]
    }

    async fn render(&self, input: StagedInput) -> Result<Vec<DerivativeRecord>> {
        let mut records = Vec::new();
        let mut first_error: Option<PreviewError> = None;

        if let Some(tool) = self.text_tool() {
            match extract_text(
                tool,
                input.path(),
                input.work_dir(),
                self.config.text_limit_bytes,
                self.config.timeouts.pdf,
            )
            .await
            {
                Ok((path, text, truncated)) => {
                    let mut record = new_record(
                        Kind::PdfText,
                        path,
                        "text/plain",
                        json!({
                            "previewer": "pdf",
                            "tool": "pdftotext",
                            "truncated": truncated,
                            "bytes": text.len(),
                        }),
                    );
                    record.text = Some(text);
                    records.push(record);
                }
                Err(err) => first_error = Some(err),
            }
        }

        if let Some(tool) = self.page_tool() {
            match rasterise_page(
                tool,
                input.path(),
                input.work_dir(),
                self.config.timeouts.pdf,
            )
            .await
            {
                Ok(path) => {
                    let (width, height) = image::image_dimensions(&path)
                        .map_err(|err| PreviewError::Image(err.to_string()))?;
                    let mut record = new_record(
                        Kind::PdfPage1,
                        path,
                        "image/png",
                        json!({
                            "previewer": "pdf",
                            "tool": "pdftoppm",
                            "page": 1,
                            "dpi": 96,
                        }),
                    );
                    record.width = Some(width);
                    record.height = Some(height);
                    records.push(record);
                }
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
            }
        }

        if records.is_empty() {
            return Err(first_error.unwrap_or_else(|| {
                PreviewError::Unsupported("no PDF tool produced a derivative".into())
            }));
        }
        Ok(records)
    }
}

async fn extract_text(
    tool: &Path,
    input: &Path,
    work_dir: &Path,
    limit: usize,
    timeout: std::time::Duration,
) -> Result<(PathBuf, String, bool)> {
    let spec = SidecarSpec {
        program: tool.to_path_buf(),
        args: vec![
            OsString::from("-layout"),
            OsString::from("-enc"),
            OsString::from("UTF-8"),
            input.as_os_str().to_os_string(),
            OsString::from("-"),
        ],
        timeout,
        stdout_cap: limit,
        stderr_cap: 256 * 1024,
    };
    let result = sidecar::run(&spec).await?;
    if !result.success {
        return Err(PreviewError::ToolFailed {
            tool: tool.display().to_string(),
            code: result.code,
            stderr: result.stderr_text(),
        });
    }
    let mut text = String::from_utf8_lossy(&result.stdout).to_string();
    let mut truncated = result.stdout_truncated;
    if text.len() > limit {
        let (clipped, _) = super::util::truncate_utf8(&text, limit);
        text = clipped.to_string();
        truncated = true;
    }
    let path = write_text(work_dir, "pdf.txt", &text).await?;
    Ok((path, text, truncated))
}

async fn rasterise_page(
    tool: &Path,
    input: &Path,
    work_dir: &Path,
    timeout: std::time::Duration,
) -> Result<PathBuf> {
    let prefix = work_dir.join("pdfpage");
    let spec = SidecarSpec {
        program: tool.to_path_buf(),
        args: vec![
            OsString::from("-f"),
            OsString::from("1"),
            OsString::from("-l"),
            OsString::from("1"),
            OsString::from("-r"),
            OsString::from("96"),
            OsString::from("-png"),
            OsString::from("-singlefile"),
            input.as_os_str().to_os_string(),
            prefix.as_os_str().to_os_string(),
        ],
        timeout,
        stdout_cap: 64 * 1024,
        stderr_cap: 256 * 1024,
    };
    let result = sidecar::run(&spec).await?;
    if !result.success {
        return Err(PreviewError::ToolFailed {
            tool: tool.display().to_string(),
            code: result.code,
            stderr: result.stderr_text(),
        });
    }

    // `-singlefile` writes `<prefix>.png`; older builds may write
    // `<prefix>-1.png`. Accept either, deterministically.
    for candidate in ["pdfpage.png", "pdfpage-1.png", "pdfpage-01.png"] {
        let path = work_dir.join(candidate);
        if path.is_file() {
            return Ok(path);
        }
    }
    Err(PreviewError::Image(
        "pdftoppm did not produce a page image".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_support_requires_a_tool() {
        let mut config = PreviewConfig::new("/tmp/derived");
        config.tools.pdftotext = None;
        config.tools.pdftoppm = None;
        let previewer = PdfPreviewer::new(Arc::new(config));
        let hash = "a".repeat(64);
        let req = PreviewRequest {
            blob_hash: &hash,
            mime: "application/pdf",
            media_kind: "document",
            filename: Some("doc.pdf"),
            size: 10,
        };
        assert!(!previewer.supports(&req));
    }
}
