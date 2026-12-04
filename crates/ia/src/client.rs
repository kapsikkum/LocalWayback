//! Polite HTTP access to archive.org and web.archive.org.
//!
//! All requests share a per-host limiter (at most two concurrent, at least one
//! request per second by default) and identify the instance in `User-Agent`.
//! Downloads are resumable with `Range` and use jittered exponential backoff.
//!
//! Every request, metadata and CDX included, is sent by [`IaClient::send_get`],
//! which follows at most [`MAX_REDIRECTS`] redirects by hand. Each hop is
//! resolved and checked for public addresses, and the connection is pinned to
//! exactly the addresses that were checked (`resolve_to_addrs`), so a DNS
//! answer cannot change between the check and the connect (rebinding) and a
//! redirect cannot lead into a private network.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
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

/// Redirects followed per request. IA itself needs one or two.
pub const MAX_REDIRECTS: usize = 5;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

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
        let http = build_http(None)?;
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
                Err(err @ (IaError::PrivateTarget(_) | IaError::InvalidUrl(_))) => {
                    return Err(err);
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

    /// `GET url` with manual, checked redirects. `range_from` adds
    /// `Range: bytes=N-` to every hop.
    async fn send_get(&self, url: &str, range_from: Option<u64>) -> Result<reqwest::Response> {
        let mut current = Url::parse(url).map_err(|err| IaError::InvalidUrl(err.to_string()))?;
        for _ in 0..=MAX_REDIRECTS {
            let client = if self.config.allow_private_targets {
                ensure_http_scheme(&current)?;
                self.http.clone()
            } else {
                match resolve_public(&current).await? {
                    Some((host, addrs)) => build_http(Some((host.as_str(), addrs.as_slice())))?,
                    None => self.http.clone(),
                }
            };
            let mut request = client.get(current.clone());
            if let Some(offset) = range_from.filter(|offset| *offset > 0) {
                request = request.header(reqwest::header::RANGE, format!("bytes={offset}-"));
            }
            let response = request.send().await?;
            if !response.status().is_redirection() {
                return Ok(response);
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let Some(location) = location else {
                return Ok(response);
            };
            current = current
                .join(&location)
                .map_err(|err| IaError::InvalidUrl(format!("bad redirect target: {err}")))?;
        }
        Err(IaError::InvalidUrl(format!(
            "more than {MAX_REDIRECTS} redirects from {url}"
        )))
    }

    async fn get_bytes(&self, url: &str) -> Result<Vec<u8>> {
        let mut last_error = String::new();
        for attempt in 1..=self.config.max_attempts.max(1) {
            let _permit = self.politeness.acquire(url).await?;
            match self.send_get(url, None).await {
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
                Err(err @ (IaError::PrivateTarget(_) | IaError::InvalidUrl(_))) => {
                    return Err(err);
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
        let response = self.send_get(url, Some(offset)).await?;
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

fn build_http(pin: Option<(&str, &[SocketAddr])>) -> std::result::Result<reqwest::Client, reqwest::Error> {
    let mut builder = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(REQUEST_TIMEOUT)
        // Redirects are followed by `IaClient::send_get` so every hop is checked.
        .redirect(reqwest::redirect::Policy::none());
    if let Some((host, addrs)) = pin {
        builder = builder.resolve_to_addrs(host, addrs);
    }
    builder.build()
}

fn ensure_http_scheme(url: &Url) -> Result<()> {
    if matches!(url.scheme(), "http" | "https") {
        Ok(())
    } else {
        Err(IaError::InvalidUrl(format!(
            "unsupported scheme {}",
            url.scheme()
        )))
    }
}

/// Check one URL and return the addresses a connection must be pinned to.
///
/// `None` means the host is an IP literal, which needs no DNS and so no pin.
/// Every address the name resolves to must be public; a single private answer
/// refuses the whole name.
async fn resolve_public(url: &Url) -> Result<Option<(String, Vec<SocketAddr>)>> {
    ensure_http_scheme(url)?;
    let host = url
        .host()
        .ok_or_else(|| IaError::InvalidUrl("URL has no host".to_string()))?;
    let domain = match host {
        url::Host::Ipv4(ip) => {
            return if is_public_ip(IpAddr::V4(ip)) {
                Ok(None)
            } else {
                Err(IaError::PrivateTarget(ip.to_string()))
            };
        }
        url::Host::Ipv6(ip) => {
            return if is_public_ip(IpAddr::V6(ip)) {
                Ok(None)
            } else {
                Err(IaError::PrivateTarget(ip.to_string()))
            };
        }
        url::Host::Domain(domain) => domain.trim_end_matches('.').to_ascii_lowercase(),
    };
    if domain == "localhost" || domain.ends_with(".localhost") {
        return Err(IaError::PrivateTarget(domain));
    }
    let port = url.port_or_known_default().unwrap_or(80);
    let addresses: Vec<SocketAddr> = tokio::net::lookup_host((domain.as_str(), port))
        .await
        .map_err(|err| IaError::InvalidUrl(format!("cannot resolve {domain}: {err}")))?
        .collect();
    if addresses.is_empty() {
        return Err(IaError::InvalidUrl(format!("{domain} resolved to nothing")));
    }
    for address in &addresses {
        if !is_public_ip(address.ip()) {
            return Err(IaError::PrivateTarget(address.ip().to_string()));
        }
    }
    Ok(Some((domain, addresses)))
}

/// Reject loopback, private, link-local, CGNAT, multicast and transition-
/// mechanism targets (see [`is_public_ip`]).
pub async fn ensure_public_url(url: &str) -> Result<()> {
    let parsed = Url::parse(url).map_err(|err| IaError::InvalidUrl(err.to_string()))?;
    resolve_public(&parsed).await.map(|_| ())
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
        // 0.0.0.0/8 "this network"
        || octets[0] == 0
        // 240.0.0.0/4 reserved
        || octets[0] >= 240
        // CGNAT 100.64.0.0/10
        || (octets[0] == 100 && (64..=127).contains(&octets[1]))
        // 192.0.0.0/24 IETF protocol assignments
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
        // 192.88.99.0/24 6to4 relay anycast
        || (octets[0] == 192 && octets[1] == 88 && octets[2] == 99)
        // 198.18.0.0/15 benchmarking
        || (octets[0] == 198 && (octets[1] == 18 || octets[1] == 19)))
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    // ::ffff:a.b.c.d carries an IPv4 address; judge that address.
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_public_ipv4(mapped);
    }
    let s = ip.segments();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        // unique local fc00::/7
        || (s[0] & 0xfe00) == 0xfc00
        // link-local fe80::/10 and deprecated site-local fec0::/10
        || (s[0] & 0xffc0) == 0xfe80
        || (s[0] & 0xffc0) == 0xfec0
        // IPv4-compatible ::a.b.c.d (deprecated) and IPv4-translated ::ffff:0:a.b.c.d
        || (s[..6] == [0, 0, 0, 0, 0, 0])
        || (s[..5] == [0, 0, 0, 0, 0xffff] && s[5] == 0)
        // discard-only 100::/64
        || (s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0)
        // NAT64 64:ff9b::/96 and local-use 64:ff9b:1::/48
        || (s[0] == 0x0064 && s[1] == 0xff9b && (s[2..6] == [0, 0, 0, 0] || s[2] == 1))
        // 6to4 2002::/16
        || s[0] == 0x2002
        // IETF protocol assignments 2001::/23 (Teredo 2001::/32 included)
        || (s[0] == 0x2001 && s[1] < 0x0200)
        // documentation 2001:db8::/32 and 3fff::/20
        || (s[0] == 0x2001 && s[1] == 0x0db8)
        || (s[0] == 0x3fff && s[1] < 0x1000))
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
            "240.0.0.1",
            "0.1.2.3",
            // NAT64, 6to4, documentation, IPv4-compatible, IPv4-mapped private
            "64:ff9b::7f00:1",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b:1::1",
            "2002:7f00:1::1",
            "2002:c0a8:101::",
            "2001:db8::1",
            "2001::1",
            "::7f00:1",
            "::a9fe:a9fe",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:0:7f00:1",
            "fec0::1",
        ] {
            let ip: IpAddr = address.parse().expect("ip");
            assert!(!is_public_ip(ip), "{address} must not be public");
        }
        assert!(is_public_ip("8.8.8.8".parse().expect("ip")));
        assert!(is_public_ip("::ffff:8.8.8.8".parse().expect("ip")));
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

    #[tokio::test]
    async fn ip_literal_urls_are_judged_by_address() {
        for url in [
            "http://[::1]/",
            "http://[64:ff9b::7f00:1]/x",
            "http://[2002:7f00:1::1]/x",
            "http://[::ffff:169.254.169.254]/x",
            "http://2130706433/",
            "http://0x7f.1/",
            "http://localhost./",
            "http://svc.localhost/",
        ] {
            let err = ensure_public_url(url).await.expect_err(url);
            assert!(matches!(err, IaError::PrivateTarget(_)), "{url}: {err}");
        }
        assert!(ensure_public_url("https://8.8.8.8/").await.is_ok());
        assert!(
            ensure_public_url("https://[2001:4860:4860::8888]/")
                .await
                .is_ok()
        );
    }

    /// Serve canned raw HTTP responses keyed by request path.
    async fn mock(routes: Vec<(&'static str, &'static str)>) -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let routes = routes.clone();
                tokio::spawn(async move {
                    let mut buffer = [0u8; 2048];
                    let read = socket.read(&mut buffer).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                    let path = request
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .to_string();
                    let body = routes
                        .iter()
                        .find(|(route, _)| *route == path)
                        .map(|(_, response)| *response)
                        .unwrap_or("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    let _ = socket.write_all(body.as_bytes()).await;
                });
            }
        });
        addr
    }

    fn lab_client(allow_private: bool) -> IaClient {
        IaClient::new(IaClientConfig {
            max_attempts: 1,
            min_interval: Duration::ZERO,
            allow_private_targets: allow_private,
            ..IaClientConfig::default()
        })
        .expect("client")
    }

    #[tokio::test]
    async fn strict_client_refuses_private_hosts_for_every_request_kind() {
        let addr = mock(vec![(
            "/metadata/x",
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        )])
        .await;
        let client = lab_client(false);
        let url = format!("http://{addr}/metadata/x");
        // Metadata/CDX go through get_bytes, downloads through send_get.
        let err = client.get_bytes(&url).await.expect_err("get_bytes");
        assert!(matches!(err, IaError::PrivateTarget(_)), "{err}");
        let err = client.send_get(&url, None).await.expect_err("send_get");
        assert!(matches!(err, IaError::PrivateTarget(_)), "{err}");
    }

    #[tokio::test]
    async fn redirects_are_followed_by_hand_and_capped() {
        let addr = mock(vec![
            (
                "/a",
                "HTTP/1.1 302 Found\r\nLocation: /b\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ),
            (
                "/b",
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
            ),
            (
                "/loop",
                "HTTP/1.1 302 Found\r\nLocation: /loop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ),
        ])
        .await;
        let client = lab_client(true);
        let response = client
            .send_get(&format!("http://{addr}/a"), None)
            .await
            .expect("follows one redirect");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(response.text().await.expect("body"), "ok");

        let err = client
            .send_get(&format!("http://{addr}/loop"), None)
            .await
            .expect_err("redirect loop is capped");
        assert!(
            matches!(&err, IaError::InvalidUrl(message) if message.contains("redirects")),
            "{err}"
        );
    }

    #[tokio::test]
    async fn redirect_to_a_non_http_scheme_is_refused() {
        let addr = mock(vec![(
            "/a",
            "HTTP/1.1 302 Found\r\nLocation: file:///etc/passwd\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )])
        .await;
        let err = lab_client(true)
            .send_get(&format!("http://{addr}/a"), None)
            .await
            .expect_err("scheme");
        assert!(matches!(err, IaError::InvalidUrl(_)), "{err}");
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
