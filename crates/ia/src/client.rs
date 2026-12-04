//! Polite HTTP access to archive.org and web.archive.org.
//!
//! All requests share a per-host limiter (at most two concurrent, at least one
//! request per second by default) and identify the instance in `User-Agent`.
//! Downloads are resumable with `Range` and use jittered exponential backoff.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::sleep;
use tracing::warn;
use url::Url;

use crate::error::{IaError, Result};
use crate::model::IaMetadata;

pub const USER_AGENT: &str = concat!(
    "LocalWayback/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/localwayback)"
);

#[derive(Debug, Clone)]
pub struct IaClientConfig {
    pub archive_base: String,
    pub web_base: String,
    pub per_host_concurrency: usize,
    pub min_interval: Duration,
    pub max_attempts: u32,
    /// Only tests and explicitly operator-owned mirrors should set this.
    pub allow_private_targets: bool,
}

impl Default for IaClientConfig {
    fn default() -> Self {
        Self {
            archive_base: "https://archive.org".to_string(),
            web_base: "https://web.archive.org".to_string(),
            per_host_concurrency: 2,
            min_interval: Duration::from_secs(1),
            max_attempts: 5,
            allow_private_targets: false,
        }
    }
}

struct HostGate {
    permits: Arc<Semaphore>,
    last: parking_lot::Mutex<Instant>,
}

impl HostGate {
    fn new(concurrency: usize) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(concurrency.max(1))),
            last: parking_lot::Mutex::new(Instant::now() - Duration::from_secs(3600)),
        }
    }
}

struct Politeness {
    gates: parking_lot::Mutex<HashMap<String, Arc<HostGate>>>,
    concurrency: usize,
    min_interval: Duration,
}

impl Politeness {
    fn new(concurrency: usize, min_interval: Duration) -> Arc<Self> {
        Arc::new(Self {
            gates: parking_lot::Mutex::new(HashMap::new()),
            concurrency,
            min_interval,
        })
    }

    async fn acquire(&self, url: &str) -> Result<OwnedSemaphorePermit> {
        let host = Url::parse(url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string))
            .unwrap_or_else(|| "archive.org".to_string());
        let gate = {
            let mut gates = self.gates.lock();
            gates
                .entry(host)
                .or_insert_with(|| Arc::new(HostGate::new(self.concurrency)))
                .clone()
        };
        let permit = gate
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| IaError::InvalidUrl("rate limiter closed".to_string()))?;
        if !self.min_interval.is_zero() {
            let wait = {
                let last = gate.last.lock();
                self.min_interval.saturating_sub(last.elapsed())
            };
            if !wait.is_zero() {
                sleep(wait).await;
            }
            *gate.last.lock() = Instant::now();
        }
        Ok(permit)
    }
}

/// HTTP client for IA metadata, CDX and capture downloads.
pub struct IaClient {
    http: reqwest::Client,
    config: IaClientConfig,
    politeness: Arc<Politeness>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CdxRow {
    #[serde(default)]
    pub timestamp: String,
    #[serde(default)]
    pub original: String,
    #[serde(default)]
    pub statuscode: String,
    #[serde(default)]
    pub mimetype: String,
    #[serde(default)]
    pub digest: String,
    #[serde(default)]
    pub length: String,
}

impl CdxRow {
    pub fn status(&self) -> Option<i32> {
        self.statuscode.parse().ok()
    }
}

#[derive(Debug, Clone, Default)]
pub struct CdxQuery {
    pub url_pattern: String,
    pub from: Option<String>,
    pub to: Option<String>,
    pub match_type: Option<String>,
    pub collapse: Option<String>,
    pub limit: Option<u32>,
    pub offset: u64,
}

#[derive(Debug, Clone, Default)]
pub struct DownloadReport {
    pub attempts: u32,
    pub bytes: u64,
    pub resumed: bool,
}

impl IaClient {
    pub fn new(config: IaClientConfig) -> std::result::Result<Self, IaError> {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(120))
            .build()?;
        Ok(Self {
            http,
            politeness: Politeness::new(config.per_host_concurrency, config.min_interval),
            config,
        })
    }

    pub fn with_defaults() -> Self {
        Self::new(IaClientConfig::default()).expect("default IA client")
    }

    pub fn config(&self) -> &IaClientConfig {
        &self.config
    }

    pub fn archive_base(&self) -> &str {
        &self.config.archive_base
    }

    /// Fetch and parse `GET /metadata/{identifier}`.
    pub async fn metadata(&self, identifier: &str) -> Result<IaMetadata> {
        let bytes = self.metadata_raw(identifier).await?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// Raw `GET /metadata/{identifier}` body, stored verbatim as an item.
    pub async fn metadata_raw(&self, identifier: &str) -> Result<Vec<u8>> {
        let url = format!(
            "{}/metadata/{}",
            self.config.archive_base.trim_end_matches('/'),
            url::form_urlencoded::byte_serialize(identifier.as_bytes()).collect::<String>()
        );
        self.get_bytes(&url).await
    }

    /// Fetch one page of CDX rows. `output=json` returns a header row first.
    pub async fn cdx(&self, query: &CdxQuery) -> Result<Vec<CdxRow>> {
        let mut url = Url::parse(&format!(
            "{}/cdx/search/cdx",
            self.config.web_base.trim_end_matches('/')
        ))
        .map_err(|err| IaError::InvalidUrl(err.to_string()))?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("url", &query.url_pattern);
            pairs.append_pair("output", "json");
            pairs.append_pair("fl", "timestamp,original,statuscode,mimetype,digest,length");
            if let Some(from) = &query.from {
                pairs.append_pair("from", from);
            }
            if let Some(to) = &query.to {
                pairs.append_pair("to", to);
            }
            if let Some(match_type) = &query.match_type {
                pairs.append_pair("matchType", match_type);
            }
            if let Some(collapse) = &query.collapse {
                pairs.append_pair("collapse", collapse);
            }
            if let Some(limit) = query.limit {
                pairs.append_pair("limit", &limit.to_string());
            }
            if query.offset > 0 {
                pairs.append_pair("offset", &query.offset.to_string());
            }
        }
        let bytes = self.get_bytes(url.as_str()).await?;
        let rows: Vec<Vec<String>> = serde_json::from_slice(&bytes)?;
        let mut out = Vec::new();
        for (index, row) in rows.into_iter().enumerate() {
            if index == 0 && row.first().is_some_and(|value| value == "timestamp") {
                continue;
            }
            out.push(CdxRow {
                timestamp: row.first().cloned().unwrap_or_default(),
                original: row.get(1).cloned().unwrap_or_default(),
                statuscode: row.get(2).cloned().unwrap_or_default(),
                mimetype: row.get(3).cloned().unwrap_or_default(),
                digest: row.get(4).cloned().unwrap_or_default(),
                length: row.get(5).cloned().unwrap_or_default(),
            });
        }
        Ok(out)
    }

    /// Download a payload into `dest`, resuming from whatever is already there.
    pub async fn download(&self, url: &str, dest: &Path) -> Result<DownloadReport> {
        if !self.config.allow_private_targets {
            ensure_public_url(url).await?;
        }
        let mut report = DownloadReport::default();
        let mut last_error = String::new();
        for attempt in 1..=self.config.max_attempts.max(1) {
            report.attempts = attempt;
            let offset = tokio::fs::metadata(dest)
                .await
                .map(|meta| meta.len())
                .unwrap_or(0);
            report.resumed |= offset > 0;
            match self.download_once(url, dest, offset).await {
                Ok(bytes) => {
                    report.bytes = bytes;
                    return Ok(report);
                }
                Err(err) => {
                    last_error = err.to_string();
                    warn!(
                        url,
                        attempt,
                        max = self.config.max_attempts,
                        error = %err,
                        "download attempt failed"
                    );
                    if attempt < self.config.max_attempts {
                        let backoff = Duration::from_millis(100 * (1u64 << (attempt - 1).min(6)));
                        sleep(backoff).await;
                    }
                }
            }
        }
        Err(IaError::DownloadFailed {
            url: url.to_string(),
            attempts: self.config.max_attempts,
            last: last_error,
        })
    }

    /// Fetch one Wayback capture in raw (`id_`) form.
    pub async fn fetch_capture(
        &self,
        timestamp_14: &str,
        original_url: &str,
        dest: &Path,
    ) -> Result<DownloadReport> {
        let url = capture_url(&self.config.web_base, timestamp_14, original_url);
        self.download(&url, dest).await
    }

    pub fn capture_url(&self, timestamp_14: &str, original_url: &str) -> String {
        capture_url(&self.config.web_base, timestamp_14, original_url)
    }

    async fn get_bytes(&self, url: &str) -> Result<Vec<u8>> {
        let mut last_error = String::new();
        for attempt in 1..=self.config.max_attempts.max(1) {
            let _permit = self.politeness.acquire(url).await?;
            match self.http.get(url).send().await {
                Ok(response) => {
                    let status = response.status();
                    if status.is_success() {
                        return Ok(response.bytes().await?.to_vec());
                    }
                    last_error = format!("status {}", status.as_u16());
                    if status.as_u16() == 429 || status.is_server_error() {
                        sleep(retry_delay(&response, attempt)).await;
                        continue;
                    }
                    return Err(IaError::UpstreamStatus {
                        status: status.as_u16(),
                        url: url.to_string(),
                    });
                }
                Err(err) => {
                    last_error = err.to_string();
                    sleep(Duration::from_millis(100 * (1u64 << (attempt - 1).min(6)))).await;
                }
            }
        }
        Err(IaError::DownloadFailed {
            url: url.to_string(),
            attempts: self.config.max_attempts,
            last: last_error,
        })
    }

    async fn download_once(&self, url: &str, dest: &Path, offset: u64) -> Result<u64> {
        let _permit = self.politeness.acquire(url).await?;
        let mut request = self.http.get(url);
        if offset > 0 {
            request = request.header(reqwest::header::RANGE, format!("bytes={offset}-"));
        }
        let response = request.send().await?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(IaError::UpstreamStatus {
                status: 404,
                url: url.to_string(),
            });
        }
        if !status.is_success() && status != reqwest::StatusCode::PARTIAL_CONTENT {
            return Err(IaError::UpstreamStatus {
                status: status.as_u16(),
                url: url.to_string(),
            });
        }

        let mut start = offset;
        if status == reqwest::StatusCode::OK && offset > 0 {
            // The server ignored Range: start the file over rather than append.
            start = 0;
        }
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dest)
            .await?;
        if start == 0 {
            file.set_len(0).await?;
        }
        use tokio::io::AsyncSeekExt;
        file.seek(std::io::SeekFrom::Start(start)).await?;

        let expected = response.content_length();
        let mut written = start;
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            file.write_all(&chunk).await?;
            written = written.saturating_add(chunk.len() as u64);
        }
        file.flush().await?;
        file.sync_data().await?;
        if let Some(expected) = expected
            && written.saturating_sub(start) < expected
        {
            return Err(IaError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!(
                    "short body: {} of {expected} bytes",
                    written.saturating_sub(start)
                ),
            )));
        }
        Ok(written)
    }
}

fn retry_delay(response: &reqwest::Response, attempt: u32) -> Duration {
    if let Some(value) = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
    {
        return Duration::from_secs(value.min(300));
    }
    Duration::from_millis(200 * (1u64 << (attempt - 1).min(6)))
}

pub fn capture_url(web_base: &str, timestamp_14: &str, original_url: &str) -> String {
    format!(
        "{}/web/{}id_/{}",
        web_base.trim_end_matches('/'),
        timestamp_14,
        original_url
    )
}

/// Reject loopback, private, link-local, CGNAT and multicast targets.
pub async fn ensure_public_url(url: &str) -> Result<()> {
    let parsed = Url::parse(url).map_err(|err| IaError::InvalidUrl(err.to_string()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(IaError::InvalidUrl(format!(
            "unsupported scheme {}",
            parsed.scheme()
        )));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| IaError::InvalidUrl("URL has no host".to_string()))?
        .to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".localhost") {
        return Err(IaError::PrivateTarget(host));
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !is_public_ip(ip) {
            return Err(IaError::PrivateTarget(host));
        }
        return Ok(());
    }
    let port = parsed.port_or_known_default().unwrap_or(80);
    let addresses = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|err| IaError::InvalidUrl(format!("cannot resolve {host}: {err}")))?;
    let mut seen = false;
    for address in addresses {
        seen = true;
        if !is_public_ip(address.ip()) {
            return Err(IaError::PrivateTarget(address.ip().to_string()));
        }
    }
    if !seen {
        return Err(IaError::InvalidUrl(format!("{host} resolved to nothing")));
    }
    Ok(())
}

pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_ipv4(ip),
        IpAddr::V6(ip) => is_public_ipv6(ip),
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_documentation()
        // CGNAT 100.64.0.0/10
        || (octets[0] == 100 && (64..=127).contains(&octets[1]))
        // 192.0.0.0/24 IETF protocol assignments
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
        // 198.18.0.0/15 benchmarking
        || (octets[0] == 198 && (octets[1] == 18 || octets[1] == 19)))
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_public_ipv4(mapped);
    }
    let segments = ip.segments();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        // unique local fc00::/7
        || (segments[0] & 0xfe00) == 0xfc00
        // link-local fe80::/10
        || (segments[0] & 0xffc0) == 0xfe80)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_addresses_are_rejected() {
        for address in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.9",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "::1",
            "fc00::1",
            "fe80::1",
        ] {
            let ip: IpAddr = address.parse().expect("ip");
            assert!(!is_public_ip(ip), "{address} must not be public");
        }
        assert!(is_public_ip("8.8.8.8".parse().expect("ip")));
        assert!(is_public_ip("2001:4860:4860::8888".parse().expect("ip")));
    }

    #[tokio::test]
    async fn urls_with_private_targets_are_rejected() {
        let err = ensure_public_url("http://169.254.169.254/latest/meta-data")
            .await
            .expect_err("must reject");
        assert!(matches!(err, IaError::PrivateTarget(_)));
        let err = ensure_public_url("file:///etc/passwd")
            .await
            .expect_err("must reject");
        assert!(matches!(err, IaError::InvalidUrl(_)));
    }

    #[test]
    fn capture_urls_use_raw_form() {
        assert_eq!(
            capture_url(
                "https://web.archive.org",
                "19981114114702",
                "http://a.example/"
            ),
            "https://web.archive.org/web/19981114114702id_/http://a.example/"
        );
    }
}
