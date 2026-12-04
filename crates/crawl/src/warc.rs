//! WARC/1.1 writer with one gzip member per record (§8.5.5).
//!
//! A run writes one segment per batch. The segment is staged under
//! `<data>/tmp/crawl`, `fsync`ed and renamed before it is ingested as a normal
//! blob; a crash therefore leaves only a `.part` file which is discarded.
//!
//! Record offsets are **decompressed** offsets, matching the import reader
//! (D038): replay can decompress a segment and slice one record without
//! gzip-member seeking. Every record carries `WARC-Block-Digest` and
//! `WARC-Payload-Digest` as `sha256:<base32>`.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::write::GzEncoder;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use time::macros::format_description;

use crate::error::{CrawlError, Result};

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub url: String,
    pub method: String,
    pub headers: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct RecordedResponse {
    pub url: String,
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub truncated: bool,
    pub remote_ip: Option<String>,
    pub elapsed_ms: u64,
    pub secure: bool,
}

#[derive(Debug, Clone)]
pub struct ExchangeMeta {
    pub run_id: String,
    pub seed_id: String,
    pub depth: u32,
    pub outcome: String,
    pub quality: Vec<String>,
    pub resolved_ip: Option<String>,
    pub elapsed_ms: u64,
    pub secure: bool,
    /// MIME from the response head, if any.
    pub mime: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CaptureMeta {
    pub url: String,
    pub status: Option<i64>,
    pub mime: Option<String>,
    pub digest: Option<String>,
    pub payload_size: u64,
    pub record_type: String,
    pub timestamp_14: String,
    pub captured_at: i64,
    pub record_id: String,
    pub warc_offset: i64,
    pub warc_length: i64,
    pub segment_index: usize,
    pub quality: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct WarcInfo {
    pub software: String,
    pub operator: String,
    pub run_id: String,
    pub seed_id: String,
    pub scope_hash: String,
    pub started: String,
}

pub struct FinishedSegment {
    pub index: usize,
    pub path: PathBuf,
    pub bytes: u64,
    pub decompressed_bytes: u64,
    pub records: u64,
}

struct Segment {
    path: PathBuf,
    file: BufWriter<File>,
    bytes: u64,
    decompressed: u64,
    records: u64,
    warcinfo_id: String,
}

pub struct WarcSink {
    dir: PathBuf,
    run_id: String,
    max_bytes: u64,
    counter: u64,
    segment: Option<Segment>,
    segments: Vec<FinishedSegment>,
    index: usize,
}

impl WarcSink {
    pub fn new(dir: impl Into<PathBuf>, run_id: impl Into<String>, max_bytes: u64) -> Self {
        Self {
            dir: dir.into(),
            run_id: run_id.into(),
            max_bytes: max_bytes.max(1024 * 1024),
            counter: 0,
            segment: None,
            segments: Vec::new(),
            index: 0,
        }
    }

    pub fn segment_index(&self) -> usize {
        self.index
    }

    /// Write the `warcinfo` record and open the first segment.
    pub fn begin(&mut self, info: &WarcInfo) -> Result<()> {
        self.open_segment()?;
        let now = OffsetDateTime::now_utc();
        let body = format!(
            "software: {}\r\nformat: WARC File Format 1.1\r\n\
             conformsTo: http://iipc.github.io/warc-specifications/specifications/warc-format/warc-1.1/\r\n\
             operator: {}\r\nrun-id: {}\r\nseed-id: {}\r\nscope-hash: {}\r\nstarted: {}\r\n",
            info.software, info.operator, info.run_id, info.seed_id, info.scope_hash, info.started
        );
        let record_id = self.next_id();
        let mut headers = self.base_headers("warcinfo", &record_id, &now, None);
        headers.push(("WARC-Filename".to_string(), self.segment_name()));
        headers.push((
            "Content-Type".to_string(),
            "application/warc-fields".to_string(),
        ));
        headers.push((
            "WARC-Block-Digest".to_string(),
            format!("sha256:{}", sha256_base32(body.as_bytes())),
        ));
        headers.push(("Content-Length".to_string(), body.len().to_string()));
        if let Some(segment) = self.segment.as_mut() {
            segment.warcinfo_id = record_id.clone();
        }
        self.write_record(&headers, body.as_bytes())
    }

    /// Write request + response + metadata for one hop.
    pub fn write_exchange(
        &mut self,
        request: &RecordedRequest,
        response: &RecordedResponse,
        meta: &ExchangeMeta,
    ) -> Result<CaptureMeta> {
        self.ensure_open()?;
        let now = OffsetDateTime::now_utc();
        let request_id = self.next_id();
        let response_id = self.next_id();
        let warcinfo_id = self
            .segment
            .as_ref()
            .map(|segment| segment.warcinfo_id.clone())
            .unwrap_or_default();

        let request_block = request_block(request);
        self.write_typed(
            "request",
            &request_id,
            &now,
            &request.url,
            &warcinfo_id,
            Some("application/http; msgtype=request"),
            &request_block,
            None,
        )?;

        let mut response_block = response_head(response);
        response_block.extend_from_slice(&response.body);
        self.prepare_record(response_block.len().saturating_add(1024) as u64)?;
        let response_offset = self
            .segment
            .as_ref()
            .map(|segment| segment.decompressed)
            .unwrap_or(0);
        let response_length = response_block.len() as u64;
        let payload_digest = sha256_base32(&response.body);
        self.write_typed(
            "response",
            &response_id,
            &now,
            &response.url,
            &warcinfo_id,
            Some("application/http; msgtype=response"),
            &response_block,
            Some(&payload_digest),
        )?;

        let metadata = serde_json::json!({
            "run_id": meta.run_id,
            "seed_id": meta.seed_id,
            "depth": meta.depth,
            "outcome": meta.outcome,
            "status": response.status,
            "mime": meta.mime,
            "quality": meta.quality,
            "truncated": response.truncated,
            "bytes": response.body.len(),
            "resolved_ip": meta.resolved_ip,
            "elapsed_ms": meta.elapsed_ms,
            "secure": meta.secure,
            "request_record": request_id,
            "response_record": response_id,
        });
        let metadata_body = serde_json::to_vec(&metadata)?;
        let metadata_id = self.next_id();
        self.write_typed(
            "metadata",
            &metadata_id,
            &now,
            &response.url,
            &warcinfo_id,
            Some("application/json"),
            &metadata_body,
            None,
        )?;

        let timestamp_14 = timestamp_14(now);
        Ok(CaptureMeta {
            url: response.url.clone(),
            status: Some(i64::from(response.status)),
            mime: meta.mime.clone(),
            digest: Some(payload_digest.clone()),
            payload_size: response.body.len() as u64,
            record_type: "response".to_string(),
            timestamp_14,
            captured_at: now.unix_timestamp().saturating_mul(1000),
            record_id: response_id,
            warc_offset: i64::try_from(response_offset).unwrap_or(i64::MAX),
            warc_length: i64::try_from(response_length).unwrap_or(i64::MAX),
            segment_index: self.index,
            quality: meta.quality.clone(),
        })
    }

    /// Write request + revisit + metadata for a `304 Not Modified`.
    ///
    /// The revisit carries the previous capture's payload digest and
    /// `WARC-Refers-To`; no payload bytes are written.
    pub fn write_revisit(
        &mut self,
        request: &RecordedRequest,
        response: &RecordedResponse,
        meta: &ExchangeMeta,
        previous_record_id: &str,
        previous_digest: &str,
    ) -> Result<CaptureMeta> {
        self.ensure_open()?;
        let now = OffsetDateTime::now_utc();
        let request_id = self.next_id();
        let revisit_id = self.next_id();
        let warcinfo_id = self
            .segment
            .as_ref()
            .map(|segment| segment.warcinfo_id.clone())
            .unwrap_or_default();

        self.write_typed(
            "request",
            &request_id,
            &now,
            &request.url,
            &warcinfo_id,
            Some("application/http; msgtype=request"),
            &request_block(request),
            None,
        )?;

        let head = response_head(response);
        self.prepare_record(head.len().saturating_add(1024) as u64)?;
        let offset = self
            .segment
            .as_ref()
            .map(|segment| segment.decompressed)
            .unwrap_or(0);
        let length = head.len() as u64;
        self.write_typed_with_extra(
            "revisit",
            &revisit_id,
            &now,
            &response.url,
            &warcinfo_id,
            Some("application/http; msgtype=response"),
            &head,
            Some(previous_digest),
            &[
                (
                    "WARC-Profile".to_string(),
                    "http://netpreserve.org/warc/1.1/revisit/identical-payload-digest".to_string(),
                ),
                ("WARC-Refers-To".to_string(), previous_record_id.to_string()),
            ],
        )?;

        let metadata = serde_json::json!({
            "run_id": meta.run_id,
            "seed_id": meta.seed_id,
            "depth": meta.depth,
            "outcome": "not_modified",
            "status": 304,
            "quality": meta.quality,
            "refers_to": previous_record_id,
            "payload_digest": previous_digest,
        });
        let metadata_body = serde_json::to_vec(&metadata)?;
        let metadata_id = self.next_id();
        self.write_typed(
            "metadata",
            &metadata_id,
            &now,
            &response.url,
            &warcinfo_id,
            Some("application/json"),
            &metadata_body,
            None,
        )?;

        Ok(CaptureMeta {
            url: response.url.clone(),
            status: Some(304),
            mime: meta.mime.clone(),
            digest: Some(previous_digest.to_string()),
            payload_size: 0,
            record_type: "revisit".to_string(),
            timestamp_14: timestamp_14(now),
            captured_at: now.unix_timestamp().saturating_mul(1000),
            record_id: revisit_id,
            warc_offset: i64::try_from(offset).unwrap_or(i64::MAX),
            warc_length: i64::try_from(length).unwrap_or(i64::MAX),
            segment_index: self.index,
            quality: meta.quality.clone(),
        })
    }

    /// Flush and close every segment. Paths are staged `.part` files.
    pub fn finish(mut self) -> Result<Vec<FinishedSegment>> {
        self.close_segment()?;
        Ok(self.segments)
    }

    fn ensure_open(&mut self) -> Result<()> {
        if self.segment.is_none() {
            self.open_segment()?;
        }
        Ok(())
    }

    fn open_segment(&mut self) -> Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let path = self
            .dir
            .join(format!("{}-{:03}.warc.gz.part", self.run_id, self.index));
        let file = File::create(&path)?;
        self.segment = Some(Segment {
            path,
            file: BufWriter::new(file),
            bytes: 0,
            decompressed: 0,
            records: 0,
            warcinfo_id: String::new(),
        });
        Ok(())
    }

    fn close_segment(&mut self) -> Result<()> {
        let Some(mut segment) = self.segment.take() else {
            return Ok(());
        };
        segment.file.flush()?;
        let inner = segment.file.into_inner().map_err(|err| {
            CrawlError::Io(std::io::Error::other(format!(
                "could not flush WARC segment: {err}"
            )))
        })?;
        inner.sync_all()?;
        drop(inner);
        self.segments.push(FinishedSegment {
            index: self.index,
            path: segment.path,
            bytes: segment.bytes,
            decompressed_bytes: segment.decompressed,
            records: segment.records,
        });
        self.index += 1;
        Ok(())
    }

    fn segment_name(&self) -> String {
        format!("{}-{:03}.warc.gz", self.run_id, self.index)
    }

    fn next_id(&mut self) -> String {
        self.counter = self.counter.saturating_add(1);
        let seed = format!(
            "{}:{}:{}:{}",
            self.run_id,
            self.index,
            self.counter,
            localwayback_core::ids::now_ms()
        );
        uuid_from_seed(seed.as_bytes())
    }

    fn base_headers(
        &self,
        kind: &str,
        record_id: &str,
        now: &OffsetDateTime,
        target: Option<&str>,
    ) -> Vec<(String, String)> {
        let mut headers = vec![
            ("WARC-Type".to_string(), kind.to_string()),
            ("WARC-Record-ID".to_string(), record_id.to_string()),
            (
                "WARC-Date".to_string(),
                now.format(&Rfc3339).unwrap_or_default(),
            ),
        ];
        if let Some(target) = target {
            headers.push(("WARC-Target-URI".to_string(), sanitize_header(target)));
        }
        headers
    }

    #[allow(clippy::too_many_arguments)]
    fn write_typed(
        &mut self,
        kind: &str,
        record_id: &str,
        now: &OffsetDateTime,
        target: &str,
        warcinfo_id: &str,
        content_type: Option<&str>,
        block: &[u8],
        payload_digest: Option<&str>,
    ) -> Result<()> {
        self.write_typed_with_extra(
            kind,
            record_id,
            now,
            target,
            warcinfo_id,
            content_type,
            block,
            payload_digest,
            &[],
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn write_typed_with_extra(
        &mut self,
        kind: &str,
        record_id: &str,
        now: &OffsetDateTime,
        target: &str,
        warcinfo_id: &str,
        content_type: Option<&str>,
        block: &[u8],
        payload_digest: Option<&str>,
        extra: &[(String, String)],
    ) -> Result<()> {
        let mut headers = self.base_headers(kind, record_id, now, Some(target));
        if !warcinfo_id.is_empty() {
            headers.push(("WARC-Warcinfo-ID".to_string(), warcinfo_id.to_string()));
        }
        if let Some(content_type) = content_type {
            headers.push(("Content-Type".to_string(), content_type.to_string()));
        }
        let block_digest = sha256_base32(block);
        headers.push((
            "WARC-Block-Digest".to_string(),
            format!("sha256:{block_digest}"),
        ));
        let payload = payload_digest.unwrap_or(&block_digest);
        let payload_header = if payload.starts_with("sha256:") {
            payload.to_string()
        } else {
            format!("sha256:{payload}")
        };
        headers.push(("WARC-Payload-Digest".to_string(), payload_header));
        headers.push(("Content-Length".to_string(), block.len().to_string()));
        for (name, value) in extra {
            headers.push((sanitize_header(name), sanitize_header(value)));
        }
        self.write_record(&headers, block)
    }

    /// Rotate before a record that would exceed the cap. The caller may then
    /// read a stable `(index, offset)` for that record.
    fn prepare_record(&mut self, record_len: u64) -> Result<()> {
        if self.segment.is_none() {
            self.open_segment()?;
        }
        let rotate = self
            .segment
            .as_ref()
            .map(|segment| {
                segment.records > 0 && segment.bytes.saturating_add(record_len) > self.max_bytes
            })
            .unwrap_or(false);
        if rotate {
            self.close_segment()?;
            self.open_segment()?;
        }
        Ok(())
    }

    fn write_record(&mut self, headers: &[(String, String)], block: &[u8]) -> Result<()> {
        let mut record = Vec::with_capacity(512 + block.len());
        record.extend_from_slice(b"WARC/1.1\r\n");
        for (name, value) in headers {
            record.extend_from_slice(name.as_bytes());
            record.extend_from_slice(b": ");
            record.extend_from_slice(value.as_bytes());
            record.extend_from_slice(b"\r\n");
        }
        record.extend_from_slice(b"\r\n");
        record.extend_from_slice(block);
        record.extend_from_slice(b"\r\n\r\n");

        if self.segment.is_none() {
            self.open_segment()?;
        }
        // Rotate before exceeding the cap, but never leave an empty segment.
        let rotate = self
            .segment
            .as_ref()
            .map(|segment| {
                segment.records > 0
                    && segment.bytes.saturating_add(record.len() as u64) > self.max_bytes
            })
            .unwrap_or(false);
        if rotate {
            self.close_segment()?;
            self.open_segment()?;
        }

        let segment = self
            .segment
            .as_mut()
            .ok_or_else(|| CrawlError::Invalid("WARC segment is not open".to_string()))?;
        let mut encoder = GzEncoder::new(&mut segment.file, Compression::default());
        encoder.write_all(&record)?;
        encoder.finish()?;
        segment.bytes = segment.bytes.saturating_add(record.len() as u64);
        segment.decompressed = segment.decompressed.saturating_add(record.len() as u64);
        segment.records += 1;
        Ok(())
    }
}

fn request_block(request: &RecordedRequest) -> Vec<u8> {
    let path = url_path(&request.url);
    let mut block = format!("{} {} HTTP/1.1\r\n", request.method, path).into_bytes();
    let mut has_host = false;
    for (name, value) in &request.headers {
        if name.eq_ignore_ascii_case("host") {
            has_host = true;
        }
        block.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    if !has_host && let Some(host) = host_of(&request.url) {
        block.extend_from_slice(format!("Host: {host}\r\n").as_bytes());
    }
    block.extend_from_slice(b"\r\n");
    block
}

fn response_head(response: &RecordedResponse) -> Vec<u8> {
    let mut block = format!(
        "HTTP/1.1 {} {}\r\n",
        response.status,
        if response.reason.is_empty() {
            "Status"
        } else {
            &response.reason
        }
    )
    .into_bytes();
    for (name, value) in &response.headers {
        block.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    block.extend_from_slice(b"\r\n");
    block
}

fn host_of(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
}

fn url_path(url: &str) -> String {
    url::Url::parse(url)
        .map(|url| match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_string(),
        })
        .unwrap_or_else(|_| "/".to_string())
}

fn sanitize_header(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch == '\r' || ch == '\n' { ' ' } else { ch })
        .collect()
}

pub fn sha256_base32(bytes: &[u8]) -> String {
    base32(&Sha256::digest(bytes))
}

/// RFC 4648 base32, uppercase, no padding (WARC digest encoding).
pub fn base32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut out = String::with_capacity((bytes.len() * 8).div_ceil(5));
    let mut buffer: u32 = 0;
    let mut bits = 0u8;
    for byte in bytes {
        buffer = (buffer << 8) | u32::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            let index = ((buffer >> bits) & 0x1f) as usize;
            out.push(ALPHABET[index] as char);
        }
    }
    if bits > 0 {
        let index = ((buffer << (5 - bits)) & 0x1f) as usize;
        out.push(ALPHABET[index] as char);
    }
    out
}

pub fn timestamp_14(now: OffsetDateTime) -> String {
    const FORMAT: &[time::format_description::FormatItem<'static>] =
        format_description!("[year][month][day][hour][minute][second]");
    now.format(FORMAT)
        .unwrap_or_else(|_| "19700101000000".to_string())
}

fn uuid_from_seed(seed: &[u8]) -> String {
    let digest = blake3::hash(seed);
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest.as_bytes()[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "urn:uuid:{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

/// Parse a WARC file written by this module (tests and export checks).
pub fn read_records(path: &Path) -> Result<Vec<localwayback_ia::warc::WarcRecord>> {
    localwayback_ia::warc::read_all(path).map_err(|err| {
        CrawlError::Invalid(format!("could not parse WARC {}: {err}", path.display()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(body: &str) -> RecordedResponse {
        RecordedResponse {
            url: "https://example.org/a".to_string(),
            status: 200,
            reason: "OK".to_string(),
            headers: vec![
                ("content-type".to_string(), "text/html".to_string()),
                ("content-encoding".to_string(), "gzip".to_string()),
            ],
            body: body.as_bytes().to_vec(),
            truncated: false,
            remote_ip: Some("93.184.216.34".to_string()),
            elapsed_ms: 12,
            secure: true,
        }
    }

    fn info() -> WarcInfo {
        WarcInfo {
            software: crate::SOFTWARE_NAME.to_string(),
            operator: "test".to_string(),
            run_id: "run-1".to_string(),
            seed_id: "seed-1".to_string(),
            scope_hash: "abc".to_string(),
            started: "2026-11-02T03:04:05Z".to_string(),
        }
    }

    fn request() -> RecordedRequest {
        RecordedRequest {
            url: "https://example.org/a".to_string(),
            method: "GET".to_string(),
            headers: vec![("Accept".to_string(), "*/*".to_string())],
        }
    }

    fn meta() -> ExchangeMeta {
        ExchangeMeta {
            run_id: "run-1".to_string(),
            seed_id: "seed-1".to_string(),
            depth: 1,
            outcome: "captured".to_string(),
            quality: vec![],
            resolved_ip: Some("93.184.216.34".to_string()),
            elapsed_ms: 12,
            secure: true,
            mime: Some("text/html".to_string()),
        }
    }

    #[test]
    fn warc_record_digests_parse() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut sink = WarcSink::new(dir.path(), "run-1", 1024 * 1024);
        sink.begin(&info()).expect("begin");
        let capture = sink
            .write_exchange(&request(), &response("<html>hi</html>"), &meta())
            .expect("exchange");
        let segments = sink.finish().expect("finish");
        assert_eq!(segments.len(), 1);

        let records = read_records(&segments[0].path).expect("parse");
        // warcinfo + request + response + metadata
        assert_eq!(records.len(), 4);
        let response_record = records
            .iter()
            .find(|record| record.record_type == "response")
            .expect("response");
        assert_eq!(
            response_record.target_uri.as_deref(),
            Some("https://example.org/a")
        );
        assert!(response_record.header("WARC-Block-Digest").is_some());
        assert!(response_record.header("WARC-Payload-Digest").is_some());
        assert!(response_record.header("WARC-Warcinfo-ID").is_some());
        assert!(
            response_record
                .header("WARC-Record-ID")
                .unwrap()
                .starts_with("urn:uuid:")
        );
        let body = sha256_base32(b"<html>hi</html>");
        let expected = format!("sha256:{body}");
        assert_eq!(
            response_record.header("WARC-Payload-Digest"),
            Some(expected.as_str())
        );
        assert_eq!(capture.record_type, "response");
        assert!(capture.warc_offset >= 0);
    }

    #[test]
    fn conditional_get_writes_a_revisit_without_payload() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut sink = WarcSink::new(dir.path(), "run-1", 1024 * 1024);
        sink.begin(&info()).expect("begin");
        let mut not_modified = response("");
        not_modified.status = 304;
        not_modified.reason = "Not Modified".to_string();
        let capture = sink
            .write_revisit(
                &request(),
                &not_modified,
                &meta(),
                "urn:uuid:00000000-0000-4000-8000-000000000000",
                "sha256:AAAA",
            )
            .expect("revisit");
        let segments = sink.finish().expect("finish");
        let records = read_records(&segments[0].path).expect("parse");
        let revisit = records
            .iter()
            .find(|record| record.record_type == "revisit")
            .expect("revisit record");
        assert_eq!(
            revisit.header("WARC-Refers-To"),
            Some("urn:uuid:00000000-0000-4000-8000-000000000000")
        );
        assert_eq!(revisit.header("WARC-Payload-Digest"), Some("sha256:AAAA"));
        assert!(revisit.content.is_empty() || revisit.content.starts_with(b"HTTP/"));
        assert_eq!(capture.payload_size, 0);
        assert_eq!(capture.record_type, "revisit");
    }

    #[test]
    fn base32_matches_known_vectors() {
        assert_eq!(base32(b""), "");
        assert_eq!(base32(b"f"), "MY");
        assert_eq!(base32(b"fo"), "MZXQ");
        assert_eq!(base32(b"foo"), "MZXW6");
        assert_eq!(base32(b"foobar"), "MZXW6YTBOI");
    }
}
