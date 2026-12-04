//! Minimal HTTP surface: health, readiness and Prometheus metrics.
//!
//! Archive routes arrive in later phases. What exists here already enforces
//! request body limits, request timeouts, a header-read timeout, and graceful
//! connection draining.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::extract::{DefaultBodyLimit, State};
use axum::http::{StatusCode, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use localwayback_core::config::ServerConfig;
use localwayback_core::db;
use localwayback_core::ids::now_ms;
use localwayback_ingest::IngestService;
use localwayback_storage::StorageRouter;
use serde_json::json;
use sqlx::SqlitePool;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;
use tracing::{debug, info, warn};

/// Shared server state.
pub struct AppState {
    pub pool: SqlitePool,
    pub router: Arc<StorageRouter>,
    pub ingest: Arc<IngestService>,
    pub data_dir: PathBuf,
    pub auth_enabled: bool,
    pub started_at_ms: i64,
    pub metrics: Metrics,
}

impl AppState {
    pub fn new(
        pool: SqlitePool,
        router: Arc<StorageRouter>,
        ingest: Arc<IngestService>,
        data_dir: PathBuf,
        auth_enabled: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            pool,
            router,
            ingest,
            data_dir,
            auth_enabled,
            started_at_ms: now_ms(),
            metrics: Metrics::default(),
        })
    }
}

#[derive(Default)]
pub struct Metrics {
    healthz_requests: AtomicU64,
    readyz_requests: AtomicU64,
    metrics_requests: AtomicU64,
}

impl Metrics {
    fn total(&self) -> u64 {
        self.healthz_requests.load(Ordering::Relaxed)
            + self.readyz_requests.load(Ordering::Relaxed)
            + self.metrics_requests.load(Ordering::Relaxed)
    }
}

/// Runtime limits for the HTTP server.
#[derive(Debug, Clone)]
pub struct ServeSettings {
    pub body_limit_bytes: usize,
    pub request_timeout: Duration,
    pub header_read_timeout: Duration,
    pub graceful_shutdown: Duration,
}

impl ServeSettings {
    pub fn from_config(config: &ServerConfig) -> Self {
        Self {
            body_limit_bytes: usize::try_from(config.request_body_limit_bytes)
                .unwrap_or(usize::MAX),
            request_timeout: Duration::from_secs(config.request_timeout_secs),
            header_read_timeout: Duration::from_secs(config.header_read_timeout_secs),
            graceful_shutdown: Duration::from_secs(config.graceful_shutdown_secs),
        }
    }
}

/// Build the axum application.
pub fn build_app(state: Arc<AppState>, settings: &ServeSettings) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .merge(crate::api::router())
        .with_state(state)
        .layer(middleware::from_fn(crate::auth::placeholder))
        .layer(DefaultBodyLimit::max(settings.body_limit_bytes))
        .layer(RequestBodyLimitLayer::new(settings.body_limit_bytes))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            settings.request_timeout,
        ))
        .layer(TraceLayer::new_for_http())
}

async fn healthz(State(state): State<Arc<AppState>>) -> Response {
    state
        .metrics
        .healthz_requests
        .fetch_add(1, Ordering::Relaxed);
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "ok\n",
    )
        .into_response()
}

async fn readyz(State(state): State<Arc<AppState>>) -> Response {
    state
        .metrics
        .readyz_requests
        .fetch_add(1, Ordering::Relaxed);
    let report = state.router.readiness().await;

    let tiers: Vec<_> = report
        .tiers
        .iter()
        .map(|tier| {
            json!({
                "tier": tier.tier,
                "healthy": tier.healthy,
                "writable": tier.writable,
                "readable": tier.readable,
                "error": tier.error,
            })
        })
        .collect();

    let body = json!({
        "ready": report.ready,
        "db_ok": report.db_ok,
        "tiers": tiers,
    });

    let status = if report.ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(body)).into_response()
}

async fn metrics(State(state): State<Arc<AppState>>) -> Response {
    state
        .metrics
        .metrics_requests
        .fetch_add(1, Ordering::Relaxed);

    let db_up = db::health(&state.pool).await.is_ok();
    let uptime = now_ms().saturating_sub(state.started_at_ms) as f64 / 1000.0;
    let writable = state
        .router
        .tiers()
        .filter(|tier| tier.config.writable)
        .count();
    let total = state.metrics.total();

    let body = format!(
        "# HELP localwayback_http_requests_total Total HTTP requests handled by this process.\n\
         # TYPE localwayback_http_requests_total counter\n\
         localwayback_http_requests_total{{endpoint=\"/healthz\"}} {}\n\
         localwayback_http_requests_total{{endpoint=\"/readyz\"}} {}\n\
         localwayback_http_requests_total{{endpoint=\"/metrics\"}} {}\n\
         # HELP localwayback_uptime_seconds Process uptime in seconds.\n\
         # TYPE localwayback_uptime_seconds gauge\n\
         localwayback_uptime_seconds {uptime}\n\
         # HELP localwayback_db_up 1 when the database responds to a ping.\n\
         # TYPE localwayback_db_up gauge\n\
         localwayback_db_up {}\n\
         # HELP localwayback_writable_tiers Number of configured writable tiers.\n\
         # TYPE localwayback_writable_tiers gauge\n\
         localwayback_writable_tiers {writable}\n\
         # HELP localwayback_requests_total Total requests observed (all routes above).\n\
         # TYPE localwayback_requests_total counter\n\
         localwayback_requests_total {total}\n",
        state.metrics.healthz_requests.load(Ordering::Relaxed),
        state.metrics.readyz_requests.load(Ordering::Relaxed),
        state.metrics.metrics_requests.load(Ordering::Relaxed),
        u8::from(db_up),
    );

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        body,
    )
        .into_response()
}

/// Run the HTTP server until `shutdown` is cancelled.
///
/// Connections are drained for `settings.graceful_shutdown` before being
/// aborted. Header reads are capped by `settings.header_read_timeout`, which
/// also mitigates slow-loris clients.
pub async fn serve(
    state: Arc<AppState>,
    addr: SocketAddr,
    settings: ServeSettings,
    shutdown: CancellationToken,
) -> crate::Result<()> {
    let app = build_app(state.clone(), &settings);
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|source| crate::ServerError::Bind {
            addr: addr.to_string(),
            source,
        })?;
    if !state.auth_enabled {
        warn!(
            "auth.enabled = false: mutating /api/v1 routes are unauthenticated \
             (Phase 2 only; middleware slot is ready)"
        );
    }
    info!(%addr, "HTTP server listening");

    let mut builder =
        hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new());
    builder
        .http1()
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(Some(settings.header_read_timeout));

    let graceful = hyper_util::server::graceful::GracefulShutdown::new();

    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        warn!(error = %err, "accept failed");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                let service = hyper_util::service::TowerToHyperService::new(app.clone());
                let connection = builder.serve_connection_with_upgrades(
                    hyper_util::rt::TokioIo::new(stream),
                    service,
                );
                let watched = graceful.watch(connection.into_owned());
                tokio::spawn(async move {
                    if let Err(err) = watched.await {
                        debug!(peer = %peer, error = %err, "connection closed with error");
                    }
                });
            }
        }
    }

    drop(listener);
    info!("shutting down HTTP server; draining connections");

    if tokio::time::timeout(settings.graceful_shutdown, graceful.shutdown())
        .await
        .is_err()
    {
        warn!(
            timeout_secs = settings.graceful_shutdown.as_secs(),
            "graceful shutdown timed out; remaining connections were dropped"
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use localwayback_core::config::{Config, DatabaseConfig};
    use tower::ServiceExt;

    async fn state() -> (tempfile::TempDir, Arc<AppState>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let pool = db::connect(&DatabaseConfig {
            url: format!("sqlite://{}", dir.path().join("test.db").display()),
            max_connections: 2,
        })
        .await
        .expect("connect");
        db::migrate(&pool).await.expect("migrate");

        let mut config = Config::default();
        config.storage.data_dir = dir.path().join("data");
        config.storage.tiers[0].root = Some(dir.path().join("hot"));
        let router = Arc::new(
            StorageRouter::new(&config.storage, pool.clone(), None)
                .await
                .expect("router"),
        );
        let data_dir = dir.path().join("data");
        let ingest = localwayback_ingest::IngestService::new(
            pool.clone(),
            router.clone(),
            &data_dir,
            config.uploads.clone(),
        )
        .expect("ingest");
        (dir, AppState::new(pool, router, ingest, data_dir, false))
    }

    #[tokio::test]
    async fn health_and_ready_endpoints() {
        let (_dir, state) = state().await;
        let app = build_app(state, &ServeSettings::from_config(&ServerConfig::default()));

        let response = app
            .clone()
            .oneshot(
                Request::get("/healthz")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);

        let response = app
            .clone()
            .oneshot(
                Request::get("/readyz")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        let json: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(json["ready"], true);
        assert_eq!(json["db_ok"], true);

        let response = app
            .oneshot(
                Request::get("/metrics")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        let text = String::from_utf8(body.to_vec()).expect("utf8");
        assert!(text.contains("localwayback_db_up 1"), "{text}");
    }
}
