//! robots.txt cache stored in `crawl_hosts` (§8.5.3).
//!
//! Rules:
//! * `2xx` → parse and cache with the ETag for 24 h.
//! * `304` → reuse the cached body, refresh the timestamp.
//! * `404`/`410` → allow everything (and remember that).
//! * `401`/`403` → treat as a full disallow; a protected robots.txt is a "no".
//! * `5xx`, timeout or transport error → **defer the host**; never guess.
//!
//! A deferred or blocklisted host has no gate that says "allow".

use std::sync::Arc;
use std::time::Duration;

use sqlx::AnyPool;

use localwayback_core::ids::now_ms;

use crate::error::Result;
use crate::fetch::{FetchRequest, HttpFetcher};
use crate::model::HostState;
use crate::repo;
use crate::robots::Robots;

#[derive(Debug, Clone)]
pub struct RobotsGate {
    pub robots: Robots,
    pub status: String,
}

#[derive(Debug, Clone)]
pub enum Gate {
    Allowed(RobotsGate),
    Disallowed { reason: String },
    Deferred { reason: String },
}

impl Gate {
    pub fn allows(&self, path_and_query: &str) -> bool {
        match self {
            Gate::Allowed(gate) => gate.robots.allowed(path_and_query),
            Gate::Disallowed { .. } | Gate::Deferred { .. } => false,
        }
    }

    pub fn crawl_delay(&self) -> Option<Duration> {
        match self {
            Gate::Allowed(gate) => gate.robots.crawl_delay(),
            _ => None,
        }
    }

    pub fn sitemaps(&self) -> &[String] {
        match self {
            Gate::Allowed(gate) => gate.robots.sitemaps(),
            _ => &[],
        }
    }
}

#[derive(Debug, Clone)]
pub struct RobotsCacheConfig {
    pub ttl: Duration,
    pub user_agent: String,
}

/// How long a failed robots.txt fetch is remembered.
const DEFERRED_TTL: Duration = Duration::from_secs(60);

pub struct RobotsCache {
    pool: AnyPool,
    fetcher: Arc<dyn HttpFetcher>,
    config: RobotsCacheConfig,
}

impl RobotsCache {
    pub fn new(pool: AnyPool, fetcher: Arc<dyn HttpFetcher>, config: RobotsCacheConfig) -> Self {
        Self {
            pool,
            fetcher,
            config,
        }
    }

    /// Gate for `host`, fetching robots.txt only when the cache is stale.
    /// `origin` is `scheme://host[:port]`.
    pub async fn gate(&self, host: &str, origin: &str, force: bool) -> Result<Gate> {
        let state = repo::get_host(&self.pool, host).await?;
        if state.as_ref().is_some_and(|state| state.blocklisted) {
            return Ok(Gate::Disallowed {
                reason: format!("{host} is blocklisted by the operator"),
            });
        }
        if !force
            && let Some(state) = &state
            && self.is_fresh(state)
        {
            return Ok(gate_from_state(state));
        }
        self.fetch_and_store(host, origin, state).await
    }

    /// Force a refresh (the `crawl_robots_refresh` job and admin override).
    pub async fn refresh(&self, host: &str, origin: &str) -> Result<Gate> {
        let state = repo::get_host(&self.pool, host).await?;
        self.fetch_and_store(host, origin, state).await
    }

    fn is_fresh(&self, state: &HostState) -> bool {
        // A failed robots.txt fetch is not an answer. Hold it just long enough
        // that one batch does not ask again for every URL.
        let ttl = if state.robots_status.as_deref() == Some("deferred") {
            DEFERRED_TTL.min(self.config.ttl)
        } else {
            self.config.ttl
        };
        state.robots_fetched_at.is_some_and(|fetched| {
            let age = now_ms().saturating_sub(fetched).max(0) as u64;
            age < ttl.as_millis() as u64
        })
    }

    async fn fetch_and_store(
        &self,
        host: &str,
        origin: &str,
        previous: Option<HostState>,
    ) -> Result<Gate> {
        let url = format!("{}/robots.txt", origin.trim_end_matches('/'));
        let request = FetchRequest {
            url: url.clone(),
            headers: Vec::new(),
            if_none_match: previous
                .as_ref()
                .and_then(|state| state.robots_etag.clone()),
            if_modified_since: None,
        };
        let outcome = match self.fetcher.fetch(request).await {
            Ok(outcome) => outcome,
            Err(err) => {
                let _ = repo::record_host_failure(&self.pool, host, None).await;
                repo::upsert_robots(
                    &self.pool,
                    host,
                    "",
                    previous
                        .as_ref()
                        .and_then(|state| state.robots_etag.as_deref()),
                    "deferred",
                    None,
                    None,
                    now_ms(),
                )
                .await?;
                return Ok(Gate::Deferred {
                    reason: format!("robots.txt fetch failed: {err}"),
                });
            }
        };
        let response = outcome.final_response();
        let status = response.status;
        let etag = response.header("etag").map(str::to_string);
        let fetched_at = now_ms();

        if status == 304 {
            if let Some(previous) = previous {
                let robots = parse_cached(&previous).unwrap_or_else(Robots::allow_all);
                let sitemaps = previous.robots_sitemaps_json.clone();
                repo::upsert_robots(
                    &self.pool,
                    host,
                    &serde_json::to_string(&robots)?,
                    etag.as_deref().or(previous.robots_etag.as_deref()),
                    "ok",
                    sitemaps.as_deref(),
                    previous.crawl_delay_ms,
                    fetched_at,
                )
                .await?;
                return Ok(Gate::Allowed(RobotsGate {
                    robots,
                    status: "ok".to_string(),
                }));
            }
            // A 304 without cache is a protocol error; re-ask next time.
            return Ok(Gate::Deferred {
                reason: "robots.txt returned 304 without a cached copy".to_string(),
            });
        }

        if (200..300).contains(&status) {
            let body = String::from_utf8_lossy(&response.body);
            let robots = Robots::parse(&body, &self.config.user_agent);
            let sitemaps = serde_json::to_string(robots.sitemaps())?;
            repo::upsert_robots(
                &self.pool,
                host,
                &serde_json::to_string(&robots)?,
                etag.as_deref(),
                "ok",
                Some(&sitemaps),
                robots
                    .crawl_delay_ms
                    .map(|ms| i64::try_from(ms).unwrap_or(i64::MAX)),
                fetched_at,
            )
            .await?;
            repo::record_host_success(&self.pool, host).await?;
            return Ok(Gate::Allowed(RobotsGate {
                robots,
                status: "ok".to_string(),
            }));
        }

        if status == 404 || status == 410 {
            let robots = Robots::allow_all();
            repo::upsert_robots(
                &self.pool,
                host,
                &serde_json::to_string(&robots)?,
                etag.as_deref(),
                "missing",
                None,
                None,
                fetched_at,
            )
            .await?;
            repo::record_host_success(&self.pool, host).await?;
            return Ok(Gate::Allowed(RobotsGate {
                robots,
                status: "missing".to_string(),
            }));
        }

        if status == 401 || status == 403 {
            repo::upsert_robots(
                &self.pool,
                host,
                "",
                etag.as_deref(),
                "blocked",
                None,
                None,
                fetched_at,
            )
            .await?;
            return Ok(Gate::Disallowed {
                reason: format!("robots.txt returned {status}"),
            });
        }

        if status == 429 {
            let _ = repo::record_host_429(&self.pool, host, None).await;
        } else {
            let _ = repo::record_host_failure(&self.pool, host, None).await;
        }
        repo::upsert_robots(
            &self.pool,
            host,
            "",
            previous
                .as_ref()
                .and_then(|state| state.robots_etag.as_deref()),
            "deferred",
            None,
            None,
            fetched_at,
        )
        .await?;
        Ok(Gate::Deferred {
            reason: format!("robots.txt returned {status}"),
        })
    }
}

fn gate_from_state(state: &HostState) -> Gate {
    match state.robots_status.as_deref() {
        Some("blocked") => Gate::Disallowed {
            reason: format!("robots.txt for {} denies access", state.host),
        },
        Some("deferred") => Gate::Deferred {
            reason: format!("{} is deferred pending a robots.txt retry", state.host),
        },
        _ => {
            let robots = parse_cached(state).unwrap_or_else(Robots::allow_all);
            Gate::Allowed(RobotsGate {
                robots,
                status: state
                    .robots_status
                    .clone()
                    .unwrap_or_else(|| "ok".to_string()),
            })
        }
    }
}

fn parse_cached(state: &HostState) -> Option<Robots> {
    let json = state.robots_json.as_deref()?;
    if json.trim().is_empty() {
        return None;
    }
    serde_json::from_str(json).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch::{FetchOutcome, HopResponse};
    use async_trait::async_trait;
    use parking_lot::Mutex;

    struct FakeFetcher {
        body: &'static str,
        calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl HttpFetcher for FakeFetcher {
        async fn fetch(&self, request: FetchRequest) -> Result<FetchOutcome> {
            self.calls.lock().push(request.url.clone());
            let response = HopResponse {
                url: request.url.clone(),
                status: 200,
                reason: "OK".to_string(),
                headers: vec![("content-type".to_string(), "text/plain".to_string())],
                body: self.body.as_bytes().to_vec(),
                truncated: false,
                redirect_to: None,
                remote_ip: Some("93.184.216.34".to_string()),
                elapsed_ms: 1,
                secure: true,
                request_headers: Vec::new(),
            };
            Ok(FetchOutcome {
                hops: vec![response],
                final_url: request.url,
            })
        }
    }

    async fn pool() -> (tempfile::TempDir, AnyPool) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("robots.db");
        let pool = localwayback_core::db::connect(&localwayback_core::config::DatabaseConfig {
            url: format!("sqlite://{}", path.display()),
            max_connections: 2,
        })
        .await
        .expect("connect");
        localwayback_core::db::migrate(&pool)
            .await
            .expect("migrate");
        (dir, pool)
    }

    #[tokio::test]
    async fn robots_disallow_never_fetches_the_page() {
        let (_dir, pool) = pool().await;
        let fetcher = Arc::new(FakeFetcher {
            body: "User-agent: *\nDisallow: /private\n",
            calls: Mutex::new(Vec::new()),
        });
        let cache = RobotsCache::new(
            pool,
            fetcher.clone(),
            RobotsCacheConfig {
                ttl: Duration::from_secs(86_400),
                user_agent: "LocalWayback/test".to_string(),
            },
        );
        let gate = cache
            .gate("example.org", "https://example.org", false)
            .await
            .expect("gate");
        assert!(!gate.allows("/private/secret"));
        assert!(gate.allows("/public/page"));
        assert_eq!(
            fetcher.calls.lock().clone(),
            vec!["https://example.org/robots.txt".to_string()]
        );

        // The cache is warm: a second gate must not refetch robots.txt.
        let _ = cache
            .gate("example.org", "https://example.org", false)
            .await
            .expect("gate");
        assert_eq!(fetcher.calls.lock().len(), 1);
    }

    #[tokio::test]
    async fn a_missing_robots_file_allows_all() {
        let (_dir, pool) = pool().await;
        struct Missing;
        #[async_trait]
        impl HttpFetcher for Missing {
            async fn fetch(&self, request: FetchRequest) -> Result<FetchOutcome> {
                Ok(FetchOutcome {
                    hops: vec![HopResponse {
                        url: request.url.clone(),
                        status: 404,
                        reason: "Not Found".to_string(),
                        headers: Vec::new(),
                        body: Vec::new(),
                        truncated: false,
                        redirect_to: None,
                        remote_ip: Some("93.184.216.34".to_string()),
                        elapsed_ms: 1,
                        secure: true,
                        request_headers: Vec::new(),
                    }],
                    final_url: request.url,
                })
            }
        }
        let cache = RobotsCache::new(
            pool,
            Arc::new(Missing),
            RobotsCacheConfig {
                ttl: Duration::from_secs(86_400),
                user_agent: "LocalWayback/test".to_string(),
            },
        );
        let gate = cache
            .gate("example.org", "https://example.org", false)
            .await
            .expect("gate");
        assert!(gate.allows("/anything"));
    }
}
