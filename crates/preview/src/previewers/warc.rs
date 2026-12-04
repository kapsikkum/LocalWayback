//! Minimal plain-WARC record indexer.
//!
//! Only uncompressed `.warc` files are indexed. `.warc.gz` inputs fall through
//! to the fallback previewer: random-access offsets into a decompressed stream
//! are not meaningful without a separate index, so claiming support would lie.
//! A gzip WARC importer can add a real index later without changing this crate's
//! contract.

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;
use serde_json::{Value, json};

use crate::config::PreviewConfig;
use crate::error::{PreviewError, Result};
use crate::input::StagedInput;
use crate::kind::Kind;
use crate::service::{DerivativeRecord, PreviewRequest, Previewer};

use super::util::{extension_in, new_record, write_text};

const MAX_RECORDS: usize = 20_000;
const MAX_HEADER_BYTES: usize = 256 * 1024;
const MAX_LINE_BYTES: usize = 16 * 1024;

pub(crate) struct WarcPreviewer {
    #[allow(dead_code)]
    config: Arc<PreviewConfig>,
}

impl WarcPreviewer {
    pub(crate) fn new(config: Arc<PreviewConfig>) -> Self {
        Self { config }
    }
}

#[derive(Debug, Serialize)]
struct WarcRecord {
    #[serde(rename = "type")]
    record_type: String,
    uri: Option<String>,
    offset: u64,
    length: u64,
    content_length: u64,
}

#[async_trait]
impl Previewer for WarcPreviewer {
    fn id(&self) -> &'static str {
        "warc"
    }

    fn supports(&self, req: &PreviewRequest<'_>) -> bool {
        if req.filename.is_some_and(|name| {
            name.to_ascii_lowercase().ends_with(".warc.gz")
                || name.to_ascii_lowercase().ends_with(".warc.zst")
        }) {
            return false;
        }
        req.media_kind == "warc"
            || req.mime == "application/warc"
            || extension_in(req.filename, &["warc"])
    }

    fn kinds(&self) -> &'static [Kind] {
        &[Kind::WarcRecords]
    }

    async fn render(&self, input: StagedInput) -> Result<Vec<DerivativeRecord>> {
        let path = input.path().to_path_buf();
        let work_dir = input.work_dir().to_path_buf();
        // Parsing and JSON assembly stay off the async executor.
        let (text, meta) = tokio::task::spawn_blocking(move || -> Result<(String, Value)> {
            let (records, truncated) = parse_warc(&path)?;
            let record_count = records.len();
            let value = json!({
                "records": records,
                "record_count": record_count,
                "truncated": truncated,
            });
            let text = serde_json::to_string_pretty(&value)?;
            let meta = json!({
                "previewer": "warc",
                "record_count": record_count,
                "truncated": truncated,
                "compressed": false,
            });
            Ok((text, meta))
        })
        .await
        .map_err(|err| PreviewError::Internal(format!("warc worker panicked: {err}")))??;

        let out = write_text(&work_dir, "warc.json", &text).await?;
        Ok(vec![new_record(
            Kind::WarcRecords,
            out,
            "application/json",
            meta,
        )])
    }
}

fn parse_warc(path: &Path) -> Result<(Vec<WarcRecord>, bool)> {
    let file = std::fs::File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut offset: u64 = 0;
    let mut records = Vec::new();
    let mut truncated = false;
    let mut line = Vec::new();

    loop {
        // Find the next record header. A blank line between records is legal.
        let mut header_bytes = 0usize;
        loop {
            line.clear();
            let read = read_line_bounded(&mut reader, &mut line)?;
            if read == 0 {
                return Ok((records, truncated));
            }
            offset = offset.saturating_add(read as u64);
            header_bytes = header_bytes.saturating_add(read);
            if header_bytes > MAX_HEADER_BYTES || line.len() > MAX_LINE_BYTES {
                return Err(PreviewError::Warc("WARC header is too large".into()));
            }
            let trimmed = trim_line(&line);
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.starts_with("WARC/") {
                break;
            }
            return Err(PreviewError::Warc(format!(
                "expected a WARC record header, found {:?}",
                String::from_utf8_lossy(trimmed.as_bytes())
            )));
        }

        let record_start = offset.saturating_sub(line.len() as u64);
        let mut record_type: Option<String> = None;
        let mut uri: Option<String> = None;
        let mut content_length: u64 = 0;

        loop {
            let trimmed = trim_line(&line);
            if trimmed.is_empty() {
                break;
            }
            if let Some(value) = header_value(&trimmed, "WARC-Type") {
                record_type = Some(value);
            } else if let Some(value) = header_value(&trimmed, "WARC-Target-URI") {
                uri = Some(value);
            } else if let Some(value) = header_value(&trimmed, "Content-Length") {
                content_length = value.parse().unwrap_or(0);
            }

            line.clear();
            let read = read_line_bounded(&mut reader, &mut line)?;
            if read == 0 {
                break;
            }
            offset = offset.saturating_add(read as u64);
            header_bytes = header_bytes.saturating_add(read);
            if header_bytes > MAX_HEADER_BYTES || line.len() > MAX_LINE_BYTES {
                return Err(PreviewError::Warc("WARC header is too large".into()));
            }
        }

        let header_len = offset.saturating_sub(record_start);
        let mut remaining = content_length;
        while remaining > 0 {
            let copied = std::io::copy(&mut reader.by_ref().take(remaining), &mut std::io::sink())?;
            if copied == 0 {
                return Err(PreviewError::Warc("truncated WARC record content".into()));
            }
            remaining = remaining.saturating_sub(copied);
            offset = offset.saturating_add(copied);
        }

        records.push(WarcRecord {
            record_type: record_type.unwrap_or_else(|| "unknown".to_string()),
            uri,
            offset: record_start,
            length: header_len.saturating_add(content_length),
            content_length,
        });
        if records.len() >= MAX_RECORDS {
            truncated = true;
            break;
        }
    }

    Ok((records, truncated))
}

fn read_line_bounded<R: BufRead>(reader: &mut R, line: &mut Vec<u8>) -> std::io::Result<usize> {
    line.clear();
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok(line.len());
        }
        let newline = buf.iter().position(|byte| *byte == b'\n');
        let take = newline.map_or(buf.len(), |index| index + 1);
        if line.len().saturating_add(take) > MAX_LINE_BYTES {
            return Err(std::io::Error::other("WARC header line exceeds the limit"));
        }
        line.extend_from_slice(&buf[..take]);
        reader.consume(take);
        if newline.is_some() {
            return Ok(line.len());
        }
    }
}

fn trim_line(line: &[u8]) -> String {
    String::from_utf8_lossy(line).trim().to_string()
}

fn header_value(line: &str, name: &str) -> Option<String> {
    let (key, value) = line.split_once(':')?;
    if key.trim().eq_ignore_ascii_case(name) {
        Some(value.trim().to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_two_records_with_offsets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("fixture.warc");
        let first = "WARC/1.0\r\nWARC-Type: response\r\nWARC-Target-URI: http://example.com/\r\nContent-Length: 5\r\n\r\nhello";
        let second = "WARC/1.0\r\nWARC-Type: request\r\nWARC-Target-URI: http://example.com/a\r\nContent-Length: 3\r\n\r\nabc";
        std::fs::write(&path, format!("{first}{second}")).expect("write");
        let (records, truncated) = parse_warc(&path).expect("parse");
        assert!(!truncated);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].offset, 0);
        assert_eq!(records[0].record_type, "response");
        assert_eq!(records[0].content_length, 5);
        assert_eq!(records[0].length as usize, first.len());
        assert_eq!(records[1].offset as usize, first.len());
        assert_eq!(records[1].uri.as_deref(), Some("http://example.com/a"));
    }

    #[test]
    fn rejects_non_warc_input() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("not.warc");
        std::fs::write(&path, "hello world\n").expect("write");
        assert!(parse_warc(&path).is_err());
    }
}
