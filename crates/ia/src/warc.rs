//! Minimal streaming WARC reader.
//!
//! Records are read sequentially and never buffered as a whole file. For a
//! `warc.gz` import the recorded offsets are positions in the *decompressed*
//! byte stream: gzip member seeking is deliberately not attempted (see
//! `PLAN.md` §8.1). Plain `.warc` offsets are file offsets.

use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use flate2::read::MultiGzDecoder;

use crate::error::{IaError, Result};

pub const MAX_HEADER_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Default)]
pub struct WarcRecord {
    pub version: String,
    pub record_type: String,
    pub headers: Vec<(String, String)>,
    pub target_uri: Option<String>,
    pub date: Option<String>,
    pub content_type: Option<String>,
    /// Offset of the `WARC/` line in the (decompressed) stream.
    pub offset: u64,
    /// `Content-Length` of the record block.
    pub length: u64,
    pub content: Vec<u8>,
    pub http_status: Option<i64>,
    pub mime: Option<String>,
}

impl WarcRecord {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// `YYYYMMDDhhmmss` from `WARC-Date`.
    pub fn timestamp_14(&self) -> Option<String> {
        let date = self.date.as_deref()?;
        let digits: String = date.chars().filter(char::is_ascii_digit).take(14).collect();
        (digits.len() == 14).then_some(digits)
    }

    /// RFC3339 `WARC-Date` to epoch milliseconds.
    pub fn captured_at_ms(&self) -> Option<i64> {
        let date = self.date.as_deref()?;
        time::OffsetDateTime::parse(date, &time::format_description::well_known::Rfc3339)
            .ok()
            .map(|value| value.unix_timestamp().saturating_mul(1000))
    }

    /// Whether this record contributes a capture row.
    pub fn is_capture(&self) -> bool {
        matches!(
            self.record_type.as_str(),
            "response" | "resource" | "revisit"
        ) && self.target_uri.is_some()
    }
}

pub struct WarcReader<R: BufRead> {
    reader: R,
    position: u64,
    pending: Option<(String, u64)>,
}

impl<R: BufRead> WarcReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            position: 0,
            pending: None,
        }
    }

    /// Read the next record, or `None` at a clean end of stream.
    pub fn next_record(&mut self) -> Result<Option<WarcRecord>> {
        loop {
            let (version_line, offset) = match self.pending.take() {
                Some(pending) => pending,
                None => {
                    let offset = self.position;
                    let Some(line) = self.read_line()? else {
                        return Ok(None);
                    };
                    if line.trim().is_empty() {
                        continue;
                    }
                    (line, offset)
                }
            };

            if !version_line.starts_with("WARC/") {
                return Err(IaError::Warc(format!(
                    "expected a WARC version line at offset {offset}, found {version_line:?}"
                )));
            }

            let mut headers = Vec::new();
            let mut header_bytes = 0usize;
            loop {
                let Some(line) = self.read_line()? else {
                    return Err(IaError::Warc("truncated record headers".to_string()));
                };
                header_bytes = header_bytes.saturating_add(line.len());
                if header_bytes > MAX_HEADER_BYTES {
                    return Err(IaError::Warc("record headers are too large".to_string()));
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                if let Some((name, value)) = trimmed.split_once(':') {
                    headers.push((name.trim().to_string(), value.trim().to_string()));
                }
            }

            let length: u64 = headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("Content-Length"))
                .and_then(|(_, value)| value.parse().ok())
                .ok_or_else(|| IaError::Warc("record has no Content-Length".to_string()))?;
            let length_usize = usize::try_from(length)
                .map_err(|_| IaError::Warc("record is too large to index".to_string()))?;
            let mut content = vec![0u8; length_usize];
            self.reader
                .read_exact(&mut content)
                .map_err(|err| IaError::Warc(format!("truncated record body: {err}")))?;
            self.position = self.position.saturating_add(length);

            let record_type = headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("WARC-Type"))
                .map(|(_, value)| value.clone())
                .unwrap_or_default();
            let target_uri = headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("WARC-Target-URI"))
                .map(|(_, value)| value.clone());
            let date = headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("WARC-Date"))
                .map(|(_, value)| value.clone());
            let content_type = headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("Content-Type"))
                .map(|(_, value)| value.clone());

            let (http_status, mime) = parse_http_head(&content);
            let record = WarcRecord {
                version: version_line.trim().to_string(),
                record_type,
                headers,
                target_uri,
                date,
                content_type,
                offset,
                length,
                content,
                http_status,
                mime,
            };

            // Consume the record separator and remember a following version
            // line without losing its offset.
            loop {
                let next_offset = self.position;
                let Some(line) = self.read_line()? else {
                    return Ok(Some(record));
                };
                if line.trim().is_empty() {
                    continue;
                }
                if line.starts_with("WARC/") {
                    self.pending = Some((line, next_offset));
                    return Ok(Some(record));
                }
                return Err(IaError::Warc(format!(
                    "unexpected data after record at offset {next_offset}: {line:?}"
                )));
            }
        }
    }

    fn read_line(&mut self) -> Result<Option<String>> {
        let mut line = String::new();
        let read = self.reader.read_line(&mut line)?;
        if read == 0 {
            return Ok(None);
        }
        self.position = self.position.saturating_add(read as u64);
        Ok(Some(line))
    }
}

fn parse_http_head(content: &[u8]) -> (Option<i64>, Option<String>) {
    let head_end = content
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap_or_else(|| content.len().min(8 * 1024));
    let head = String::from_utf8_lossy(&content[..head_end]);
    let mut status = None;
    let mut mime = None;
    for (index, line) in head.lines().enumerate() {
        if index == 0 {
            let mut parts = line.split_whitespace();
            if parts.next().is_some_and(|part| part.starts_with("HTTP/")) {
                status = parts.next().and_then(|code| code.parse().ok());
            }
            continue;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("Content-Type")
        {
            mime = Some(value.split(';').next().unwrap_or(value).trim().to_string());
        }
    }
    (status, mime)
}

/// Open a WARC, transparently decompressing gzip members.
/// Check that `path` looks like a `.warc` or `.warc.gz` file.
pub fn validate_file(path: &Path, filename: &str) -> std::result::Result<(), String> {
    let lower = filename.to_ascii_lowercase();
    let gz_name = lower.ends_with(".warc.gz");
    let plain_name = lower.ends_with(".warc");
    if !gz_name && !plain_name {
        return Err(format!("{filename:?} is not a .warc or .warc.gz file"));
    }
    let mut file = File::open(path).map_err(|err| format!("could not read the file: {err}"))?;
    let mut magic = [0u8; 8];
    let read = file
        .read(&mut magic)
        .map_err(|err| format!("could not read the file: {err}"))?;
    let head = &magic[..read];
    let gzip = head.starts_with(&[0x1f, 0x8b]);
    if gz_name && !gzip {
        return Err(
            "the filename ends in .warc.gz but the file is not gzip-compressed".to_string(),
        );
    }
    if !gzip && !head.starts_with(b"WARC/") {
        return Err("the file does not start with a WARC/ record header".to_string());
    }
    Ok(())
}

pub fn open_reader(path: &Path) -> Result<Box<dyn BufRead + Send>> {
    let mut file = File::open(path)?;
    let mut magic = [0u8; 2];
    let read = file.read(&mut magic)?;
    let mut file = file;
    use std::io::Seek;
    file.seek(std::io::SeekFrom::Start(0))?;
    if read == 2 && magic == [0x1f, 0x8b] {
        Ok(Box::new(BufReader::new(MultiGzDecoder::new(
            BufReader::new(file),
        ))))
    } else {
        Ok(Box::new(BufReader::new(file)))
    }
}

/// Parse every record from a file (used by tests and small imports).
pub fn read_all(path: &Path) -> Result<Vec<WarcRecord>> {
    let mut reader = WarcReader::new(open_reader(path)?);
    let mut out = Vec::new();
    while let Some(record) = reader.next_record()? {
        out.push(record);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn record(kind: &str, uri: &str, body: &str) -> String {
        let content = format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n{body}");
        format!(
            "WARC/1.0\r\nWARC-Type: {kind}\r\nWARC-Target-URI: {uri}\r\nWARC-Date: 1998-11-14T11:47:02Z\r\nContent-Type: application/http; msgtype=response\r\nContent-Length: {}\r\n\r\n{content}\r\n\r\n",
            content.len()
        )
    }

    #[test]
    fn plain_warc_offsets_are_file_offsets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("x.warc");
        let first = record("response", "http://a.example/", "one");
        let second = record("response", "http://a.example/two", "second");
        let expected_offset = first.len() as u64;
        std::fs::write(&path, format!("{first}{second}")).expect("write");

        let records = read_all(&path).expect("parse");
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].offset, 0);
        assert_eq!(records[1].offset, expected_offset);
        assert_eq!(records[0].timestamp_14().as_deref(), Some("19981114114702"));
        assert_eq!(records[0].http_status, Some(200));
        assert_eq!(records[0].mime.as_deref(), Some("text/html"));
    }

    #[test]
    fn gzip_warc_is_transparent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("x.warc.gz");
        let data = format!(
            "{}{}",
            record("response", "http://a.example/", "one"),
            record("response", "http://b.example/", "two")
        );
        let file = File::create(&path).expect("create");
        let mut encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        encoder.write_all(data.as_bytes()).expect("write");
        encoder.finish().expect("finish");

        let records = read_all(&path).expect("parse");
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].offset, 0);
        assert!(records[1].offset > 0);
    }
}
