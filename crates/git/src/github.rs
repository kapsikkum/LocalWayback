//! GitHub REST client, reduced to the endpoints the archive needs.
//!
//! ETags and `since` keep repeat syncs cheap; rate-limit headers are logged and
//! a fully exhausted budget becomes a retryable error instead of a hard fail.

use localwayback_core::ids::now_ms;
use reqwest::StatusCode;
use reqwest::header::{
    AUTHORIZATION, ETAG, HeaderMap, HeaderValue, IF_NONE_MATCH, LINK, USER_AGENT,
};
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tracing::{debug, warn};

use crate::error::{GitError, Result};
use crate::model::{ParsedComment, ParsedThread, RateLimit, stable_local_number};

const USER_AGENT_VALUE: &str = "LocalWayback/0.4 (+https://localwayback.invalid)";
pub const DEFAULT_API_BASE: &str = "https://api.github.com";

#[derive(Debug)]
pub enum JsonResponse {
    NotModified,
    NotFound,
    Ok {
        body: Value,
        etag: Option<String>,
        next_page: Option<u32>,
        rate: RateLimit,
    },
}

#[derive(Debug)]
pub enum AttachmentFetch {
    Archived { bytes: Vec<u8> },
    TooLarge { size: u64 },
    Skipped { reason: String },
}

#[derive(Clone)]
pub struct GitHubClient {
    base: String,
    token: Option<String>,
    http: reqwest::Client,
    max_attachment_bytes: u64,
}

impl std::fmt::Debug for GitHubClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitHubClient")
            .field("base", &self.base)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("max_attachment_bytes", &self.max_attachment_bytes)
            .finish_non_exhaustive()
    }
}

impl GitHubClient {
    pub fn new(base: impl Into<String>, token: Option<String>, max_attachment_bytes: u64) -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::limited(5))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base: base.into().trim_end_matches('/').to_string(),
            token: token.filter(|value| !value.trim().is_empty()),
            http,
            max_attachment_bytes,
        }
    }

    fn headers(&self, etag: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static(USER_AGENT_VALUE));
        headers.insert(
            reqwest::header::ACCEPT,
            HeaderValue::from_static("application/vnd.github+json"),
        );
        headers.insert(
            reqwest::header::HeaderName::from_static("x-github-api-version"),
            HeaderValue::from_static("2022-11-28"),
        );
        if let Some(token) = &self.token
            && let Ok(value) = HeaderValue::from_str(&format!("Bearer {token}"))
        {
            headers.insert(AUTHORIZATION, value);
        }
        if let Some(etag) = etag
            && let Ok(value) = HeaderValue::from_str(etag)
        {
            headers.insert(IF_NONE_MATCH, value);
        }
        headers
    }

    async fn get(&self, path: &str, etag: Option<&str>) -> Result<reqwest::Response> {
        let url = format!("{}{path}", self.base);
        debug!(path, "github request");
        let response = self
            .http
            .get(&url)
            .headers(self.headers(etag))
            .send()
            .await
            .map_err(|err| GitError::Provider(format!("request failed: {err}")))?;
        let rate = rate_limit(response.headers());
        if let Some(remaining) = rate.remaining {
            match remaining {
                0 => warn!(
                    remaining,
                    reset_at = rate.reset_at.unwrap_or(0),
                    "github rate limit exhausted"
                ),
                value if value < 10 => warn!(remaining, "github rate limit is low"),
                _ => debug!(remaining, "github rate limit"),
            }
        }
        Ok(response)
    }

    pub async fn issues(
        &self,
        owner: &str,
        repo: &str,
        etag: Option<&str>,
        since: Option<i64>,
        page: u32,
    ) -> Result<JsonResponse> {
        let mut path = format!(
            "/repos/{owner}/{repo}/issues?state=all&per_page=100&sort=updated&direction=asc&page={page}"
        );
        if let Some(since) = since {
            let stamp = OffsetDateTime::from_unix_timestamp(since / 1000)
                .ok()
                .and_then(|dt| dt.format(&Rfc3339).ok())
                .unwrap_or_default();
            if !stamp.is_empty() {
                path.push_str("&since=");
                path.push_str(&stamp);
            }
        }
        self.json_response(self.get(&path, etag).await?, true).await
    }

    pub async fn issue(&self, owner: &str, repo: &str, number: i64) -> Result<JsonResponse> {
        let path = format!("/repos/{owner}/{repo}/issues/{number}");
        self.json_response(self.get(&path, None).await?, false)
            .await
    }

    pub async fn issue_comments(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
    ) -> Result<JsonResponse> {
        let path = format!("/repos/{owner}/{repo}/issues/{number}/comments?per_page=100");
        self.json_response(self.get(&path, None).await?, false)
            .await
    }

    pub async fn pull(&self, owner: &str, repo: &str, number: i64) -> Result<JsonResponse> {
        let path = format!("/repos/{owner}/{repo}/pulls/{number}");
        self.json_response(self.get(&path, None).await?, false)
            .await
    }

    /// Release list, newest first. `per_page=100` keeps the number of calls low;
    /// drafts and prereleases are included for a token with push access.
    pub async fn releases(
        &self,
        owner: &str,
        repo: &str,
        etag: Option<&str>,
        page: u32,
    ) -> Result<JsonResponse> {
        let path = format!("/repos/{owner}/{repo}/releases?per_page=100&page={page}");
        self.json_response(self.get(&path, etag).await?, true).await
    }

    async fn json_response(
        &self,
        response: reqwest::Response,
        paged: bool,
    ) -> Result<JsonResponse> {
        let status = response.status();
        let headers = response.headers().clone();
        match status {
            StatusCode::NOT_MODIFIED => Ok(JsonResponse::NotModified),
            StatusCode::NOT_FOUND => Ok(JsonResponse::NotFound),
            StatusCode::OK => {
                let etag = headers
                    .get(ETAG)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string);
                let next_page = if paged { next_page(&headers) } else { None };
                let rate = rate_limit(&headers);
                let body = response
                    .json::<Value>()
                    .await
                    .map_err(|err| GitError::Provider(format!("invalid JSON: {err}")))?;
                Ok(JsonResponse::Ok {
                    body,
                    etag,
                    next_page,
                    rate,
                })
            }
            StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS => {
                let rate = rate_limit(&headers);
                if rate.remaining == Some(0) {
                    return Err(GitError::RateLimited {
                        reset_at: rate.reset_at.unwrap_or_else(now_ms),
                    });
                }
                let body = response.text().await.unwrap_or_default();
                Err(GitError::Http {
                    status: status.as_u16(),
                    body: body.chars().take(500).collect(),
                })
            }
            _ => {
                let body = response.text().await.unwrap_or_default();
                Err(GitError::Http {
                    status: status.as_u16(),
                    body: body.chars().take(500).collect(),
                })
            }
        }
    }

    pub async fn attachment(&self, url: &str) -> Result<AttachmentFetch> {
        let mut headers = self.headers(None);
        if !self.sends_credentials_to(url) {
            headers.remove(AUTHORIZATION);
        }
        let response = self
            .http
            .get(url)
            .headers(headers)
            .send()
            .await
            .map_err(|err| GitError::Provider(format!("attachment request failed: {err}")))?;
        if !response.status().is_success() {
            return Ok(AttachmentFetch::Skipped {
                reason: format!("upstream returned HTTP {}", response.status().as_u16()),
            });
        }
        if let Some(size) = response.content_length()
            && size > self.max_attachment_bytes
        {
            return Ok(AttachmentFetch::TooLarge { size });
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|err| GitError::Provider(format!("attachment body: {err}")))?;
        if bytes.len() as u64 > self.max_attachment_bytes {
            return Ok(AttachmentFetch::TooLarge {
                size: bytes.len() as u64,
            });
        }
        Ok(AttachmentFetch::Archived {
            bytes: bytes.to_vec(),
        })
    }

    /// The token goes only to the provider API host and github.com, never to a
    /// third-party host named in an issue body.
    fn sends_credentials_to(&self, url: &str) -> bool {
        let (Ok(target), Ok(base)) = (reqwest::Url::parse(url), reqwest::Url::parse(&self.base))
        else {
            return false;
        };
        let same_provider = target.host_str() == base.host_str()
            && target.port_or_known_default() == base.port_or_known_default();
        same_provider || target.host_str() == Some("github.com")
    }

    /// Release-asset URLs come from provider JSON, not from a rendered body.
    /// Still refuse anything that is not the configured provider, github.com or
    /// its download hosts, and keep https/no-port/no-userinfo for the latter.
    pub fn allows_asset_url(&self, url: &str) -> bool {
        let (Ok(target), Ok(base)) = (reqwest::Url::parse(url), reqwest::Url::parse(&self.base))
        else {
            return false;
        };
        let same_provider = target.host_str() == base.host_str()
            && target.port_or_known_default() == base.port_or_known_default();
        if same_provider {
            return matches!(target.scheme(), "https" | "http");
        }
        if target.scheme() != "https" || target.port().is_some() || !target.username().is_empty() {
            return false;
        }
        let Some(host) = target.host_str().map(str::to_ascii_lowercase) else {
            return false;
        };
        host == "github.com"
            || host == "githubusercontent.com"
            || host.ends_with(".githubusercontent.com")
    }

    pub fn max_attachment_bytes(&self) -> u64 {
        self.max_attachment_bytes
    }
}

pub fn is_github_upstream(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("github.com/") || lower.contains("github.com:")
}

pub fn parse_issue(value: &Value) -> Option<ParsedThread> {
    let number = value.get("number")?.as_i64()?;
    let is_pull = value.get("pull_request").is_some();
    let labels = value
        .get("labels")
        .and_then(Value::as_array)
        .map(|labels| {
            labels
                .iter()
                .filter_map(|label| {
                    label
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default();
    Some(ParsedThread {
        number,
        external_id: value
            .get("id")
            .and_then(Value::as_i64)
            .map(|id| id.to_string()),
        kind: if is_pull {
            "pull_request".to_string()
        } else {
            "issue".to_string()
        },
        title: value
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        body: value
            .get("body")
            .and_then(Value::as_str)
            .map(str::to_string),
        state: value
            .get("state")
            .and_then(Value::as_str)
            .map(str::to_string),
        author: value
            .get("user")
            .and_then(|user| user.get("login"))
            .and_then(Value::as_str)
            .map(str::to_string),
        labels,
        milestone: value
            .get("milestone")
            .and_then(|milestone| milestone.get("title"))
            .and_then(Value::as_str)
            .map(str::to_string),
        created_at: parse_time(value.get("created_at")),
        updated_at: parse_time(value.get("updated_at")),
        closed_at: parse_time(value.get("closed_at")),
        comment_count: value.get("comments").and_then(Value::as_i64).unwrap_or(0),
        raw: value.clone(),
    })
}

pub fn parse_release(value: &Value) -> Option<ParsedThread> {
    let tag = value
        .get("tag_name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(&tag)
        .to_string();
    let external_id = value.get("id").map(|id| match id {
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        _ => String::new(),
    });
    let number = value
        .get("id")
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)
        .unwrap_or_else(|| stable_local_number(external_id.as_deref().unwrap_or(name.as_str())));
    let draft = value.get("draft").and_then(Value::as_bool).unwrap_or(false);
    let prerelease = value
        .get("prerelease")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let state = if draft {
        "draft"
    } else if prerelease {
        "prerelease"
    } else {
        "published"
    };
    let created_at = parse_time(value.get("created_at"));
    let published_at = parse_time(value.get("published_at"));
    Some(ParsedThread {
        number,
        external_id,
        kind: "release".to_string(),
        title: if name.is_empty() {
            "release".to_string()
        } else {
            name
        },
        body: value
            .get("body")
            .and_then(Value::as_str)
            .map(str::to_string),
        state: Some(state.to_string()),
        author: value
            .get("author")
            .and_then(|author| author.get("login"))
            .and_then(Value::as_str)
            .map(str::to_string),
        labels: Vec::new(),
        milestone: None,
        created_at,
        updated_at: published_at.or(created_at),
        closed_at: None,
        comment_count: 0,
        raw: value.clone(),
    })
}

pub fn parse_comment(value: &Value) -> Option<ParsedComment> {
    let id = value
        .get("id")
        .and_then(Value::as_i64)
        .map(|id| id.to_string())
        .or_else(|| {
            value
                .get("node_id")
                .and_then(Value::as_str)
                .map(str::to_string)
        })?;
    Some(ParsedComment {
        external_id: id,
        author: value
            .get("user")
            .and_then(|user| user.get("login"))
            .and_then(Value::as_str)
            .map(str::to_string),
        body: value
            .get("body")
            .and_then(Value::as_str)
            .map(str::to_string),
        created_at: parse_time(value.get("created_at")),
    })
}

pub fn parse_time(value: Option<&Value>) -> Option<i64> {
    let text = value?.as_str()?;
    OffsetDateTime::parse(text, &Rfc3339)
        .ok()
        .map(|dt| dt.unix_timestamp() * 1000)
}

fn rate_limit(headers: &HeaderMap) -> RateLimit {
    let value = |name: &str| -> Option<i64> {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .and_then(|text| text.trim().parse().ok())
    };
    RateLimit {
        limit: value("x-ratelimit-limit"),
        remaining: value("x-ratelimit-remaining"),
        reset_at: value("x-ratelimit-reset").map(|seconds| seconds * 1000),
    }
}

fn next_page(headers: &HeaderMap) -> Option<u32> {
    let link = headers.get(LINK)?.to_str().ok()?;
    for part in link.split(',') {
        if !part.contains("rel=\"next\"") {
            continue;
        }
        let start = part.find("page=")? + "page=".len();
        let digits: String = part[start..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if let Ok(page) = digits.parse() {
            return Some(page);
        }
    }
    None
}
