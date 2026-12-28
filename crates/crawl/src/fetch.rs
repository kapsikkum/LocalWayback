//! Fetch layer (§8.5.4).
//!
//! One `fetch` call may make several requests: redirects are followed manually
//! so every hop is captured as its own response record. DNS is resolved and
//! validated per hop (see [`crate::ssrf`]) and pinned in the reqwest client.
//!
//! Bodies are stored **as received**: automatic gzip decompression is disabled
//! and `Content-Encoding` is recorded verbatim. Extraction may decode a copy,
//! but the archive keeps the wire bytes.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use reqwest::header::{HeaderName, HeaderValue};
use tokio::time::timeout;
use url::Url;

use crate::error::{CrawlError, Result};
use crate::ssrf::{self, TargetPolicy};

pub const REDACTED_HEADERS: &[&str] = &["cookie", "authorization", "proxy-authorization"];

#[derive(Debug, Clone, Default)]
pub struct FetchRequest {
    pub url: String,
    /// Extra request headers (already redaction-safe; cookies are added here).
    pub headers: Vec<(String, String)>,
    pub if_none_match: Option<String>,
    pub if_modified_since: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HopResponse {
    pub url: String,
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub truncated: bool,
    pub redirect_to: Option<String>,
    pub remote_ip: Option<String>,
    pub elapsed_ms: u64,
    pub secure: bool,
    /// Request headers as recorded (Cookie/Authorization removed).
    pub request_headers: Vec<(String, String)>,
}

impl HopResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn content_type(&self) -> Option<String> {
        self.header("content-type").map(|value| {
            value
                .split(';')
                .next()
                .unwrap_or(value)
                .trim()
                .to_ascii_lowercase()
        })
    }

    pub fn is_redirect(&self) -> bool {
        matches!(self.status, 301 | 302 | 303 | 307 | 308)
    }
}

#[derive(Debug, Clone)]
pub struct FetchOutcome {
    pub hops: Vec<HopResponse>,
    pub final_url: String,
}

impl FetchOutcome {
    pub fn final_response(&self) -> &HopResponse {
        self.hops.last().expect("a fetch always records one hop")
    }
}

#[async_trait]
pub trait HttpFetcher: Send + Sync {
    async fn fetch(&self, request: FetchRequest) -> Result<FetchOutcome>;
}

#[derive(Debug, Clone)]
pub struct FetchConfig {
    pub user_agent: String,
    pub from_header: Option<String>,
    pub global_concurrency: usize,
    pub max_redirects: usize,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub body_idle_timeout: Duration,
    pub max_object_bytes: u64,
}

impl FetchConfig {
    pub fn from_crawl(config: &localwayback_core::config::CrawlConfig) -> Self {
        Self {
            user_agent: config.user_agent(),
            from_header: config.from_header.clone(),
            global_concurrency: config.global_concurrency,
            max_redirects: config.max_redirects,
            connect_timeout: Duration::from_secs(config.connect_timeout_secs),
            request_timeout: Duration::from_secs(config.request_timeout_secs),
            body_idle_timeout: Duration::from_secs(config.body_idle_timeout_secs),
            max_object_bytes: config.max_object_bytes,
        }
    }
}

#[derive(Clone)]
pub struct FetchClient {
    config: FetchConfig,
    policy: TargetPolicy,
}

impl FetchClient {
    pub fn new(config: FetchConfig, policy: TargetPolicy) -> Self {
        Self { config, policy }
    }

    fn client_for(&self, target: &ssrf::PinnedTarget) -> Result<reqwest::Client> {
        let mut builder = reqwest::Client::builder()
            .user_agent(&self.config.user_agent)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(self.config.connect_timeout)
            .timeout(self.config.request_timeout)
            .pool_max_idle_per_host(self.config.global_concurrency.max(1))
            // Verbatim bytes: no transparent decompression.
            .no_gzip();
        if target.host.parse::<std::net::IpAddr>().is_err() {
            builder = builder.resolve(&target.host, target.addr);
        }
        builder.build().map_err(|err| CrawlError::Http {
            url: target.host.clone(),
            message: format!("could not build HTTP client: {err}"),
        })
    }

    async fn one_hop(&self, url: &Url, request: &FetchRequest, first: bool) -> Result<HopResponse> {
        let target = ssrf::resolve(url, &self.policy).await?;
        let client = self.client_for(&target)?;
        let started = Instant::now();

        let mut builder = client.request(reqwest::Method::GET, url.clone());
        builder = builder.header(reqwest::header::ACCEPT, "*/*");
        builder = builder.header(reqwest::header::ACCEPT_ENCODING, "gzip");
        if let Some(from) = &self.config.from_header
            && !from.trim().is_empty()
        {
            builder = builder.header(reqwest::header::FROM, from);
        }
        if first {
            if let Some(etag) = &request.if_none_match {
                builder = builder.header(reqwest::header::IF_NONE_MATCH, etag);
            }
            if let Some(modified) = &request.if_modified_since {
                builder = builder.header(reqwest::header::IF_MODIFIED_SINCE, modified);
            }
        }
        let mut sent: Vec<(String, String)> = Vec::new();
        for (name, value) in &request.headers {
            let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
                continue;
            };
            let Ok(value) = HeaderValue::from_str(value) else {
                continue;
            };
            sent.push((
                name.as_str().to_string(),
                value.to_str().unwrap_or("").to_string(),
            ));
            builder = builder.header(name, value);
        }

        let response = builder.send().await.map_err(|err| CrawlError::Http {
            url: url.to_string(),
            message: err.to_string(),
        })?;
        let status = response.status();
        let reason = status.canonical_reason().unwrap_or("").to_string();
        let headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_ascii_lowercase(),
                    value.to_str().unwrap_or("").to_string(),
                )
            })
            .collect();
        let redirect_to = headers
            .iter()
            .find(|(name, _)| name == "location")
            .map(|(_, value)| value.clone());

        let mut body = Vec::new();
        let mut truncated = false;
        let cap = usize::try_from(self.config.max_object_bytes).unwrap_or(usize::MAX);
        let mut stream = response.bytes_stream();
        loop {
            match timeout(self.config.body_idle_timeout, stream.next()).await {
                Ok(Some(Ok(chunk))) => {
                    if body.len().saturating_add(chunk.len()) > cap {
                        let remaining = cap.saturating_sub(body.len());
                        body.extend_from_slice(&chunk[..remaining]);
                        truncated = true;
                        break;
                    }
                    body.extend_from_slice(&chunk);
                }
                Ok(Some(Err(err))) => {
                    // Keep what arrived: a timeout mid-body is evidence.
                    truncated = true;
                    tracing::warn!(url = %url, error = %err, "body stream failed");
                    break;
                }
                Ok(None) => break,
                Err(_) => {
                    truncated = true;
                    break;
                }
            }
        }

        let mut request_headers = vec![
            ("User-Agent".to_string(), self.config.user_agent.clone()),
            ("Accept".to_string(), "*/*".to_string()),
        ];
        request_headers.extend(sent);
        let request_headers = redact_headers(request_headers);

        Ok(HopResponse {
            url: url.to_string(),
            status: status.as_u16(),
            reason,
            headers,
            body,
            truncated,
            redirect_to: redirect_to.filter(|value| !value.trim().is_empty()),
            remote_ip: Some(target.addr.ip().to_string()),
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            secure: url.scheme() == "https",
            request_headers,
        })
    }
}

#[async_trait]
impl HttpFetcher for FetchClient {
    async fn fetch(&self, request: FetchRequest) -> Result<FetchOutcome> {
        let mut url = Url::parse(&request.url)?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(CrawlError::Invalid(format!(
                "refusing to fetch {} scheme",
                url.scheme()
            )));
        }
        let mut hops = Vec::new();
        let first_host = url.host_str().map(str::to_string);
        let mut request = request;
        let max_redirects = self.config.max_redirects;
        for hop in 0..=max_redirects {
            let response = self.one_hop(&url, &request, hop == 0).await?;
            let next = response.redirect_to.clone();
            hops.push(response);
            let Some(location) = next else {
                return Ok(FetchOutcome {
                    final_url: url.to_string(),
                    hops,
                });
            };
            if hop == max_redirects {
                return Err(CrawlError::Http {
                    url: url.to_string(),
                    message: format!("more than {max_redirects} redirects"),
                });
            }
            let next = match Url::parse(&location) {
                Ok(next) => next,
                Err(_) => url.join(&location).map_err(|err| CrawlError::Http {
                    url: url.to_string(),
                    message: format!("invalid redirect location {location:?}: {err}"),
                })?,
            };
            url = next;
            // Cookies belong to the host that set them.
            if url.host_str() != first_host.as_deref() {
                request
                    .headers
                    .retain(|(name, _)| !name.eq_ignore_ascii_case("cookie"));
            }
        }
        Ok(FetchOutcome {
            final_url: url.to_string(),
            hops,
        })
    }
}

/// Remove credentials before a request is written to WARC, and record which
/// headers were removed.
pub fn redact_headers(headers: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut out = Vec::with_capacity(headers.len());
    let mut removed: Vec<String> = Vec::new();
    for (name, value) in headers {
        let lower = name.to_ascii_lowercase();
        if REDACTED_HEADERS.contains(&lower.as_str()) {
            if !removed.iter().any(|entry| entry == &lower) {
                removed.push(lower);
            }
            continue;
        }
        out.push((name, value));
    }
    if !removed.is_empty() {
        out.push(("X-LW-Redacted".to_string(), removed.join(",")));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_redacted_from_recorded_requests() {
        let headers = vec![
            ("Accept".to_string(), "*/*".to_string()),
            ("Cookie".to_string(), "session=secret".to_string()),
            ("Authorization".to_string(), "Bearer token".to_string()),
        ];
        let redacted = redact_headers(headers);
        assert!(
            redacted
                .iter()
                .all(|(name, _)| !name.eq_ignore_ascii_case("cookie"))
        );
        assert!(
            redacted
                .iter()
                .all(|(name, _)| !name.eq_ignore_ascii_case("authorization"))
        );
        let note = redacted
            .iter()
            .find(|(name, _)| name == "X-LW-Redacted")
            .expect("redaction marker");
        assert!(note.1.contains("cookie"));
        assert!(note.1.contains("authorization"));
    }
}
