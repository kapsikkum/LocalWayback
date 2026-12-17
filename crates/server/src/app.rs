//! Minimal HTTP surface: health, readiness and Prometheus metrics.
//!
//! Archive routes arrive in later phases. What exists here already enforces
//! request body limits, request timeouts, a header-read timeout, and graceful
//! connection draining.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use localwayback_app::AppState;
use localwayback_core::config::ServerConfig;
use localwayback_core::db;
use localwayback_core::ids::now_ms;
use serde_json::json;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;
use tracing::{debug, info, warn};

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
    let mut api = Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .route("/oai", get(crate::api::oai::handle))
        .merge(crate::api::router())
        .with_state(state.clone());

    if state.config.admin.enabled {
        let admin_state = localwayback_admin::AdminState::new(
            state.pool.clone(),
            state.jobs.clone(),
            Some(state.router.clone()),
        )
        .with_config(state.config.clone());
        api = api.merge(localwayback_admin::router(admin_state));
    }

    let html = localwayback_ui::router(state.clone());
    api.merge(html)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::auth::middleware,
        ))
        .layer(DefaultBodyLimit::max(settings.body_limit_bytes))
        .layer(RequestBodyLimitLayer::new(settings.body_limit_bytes))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            settings.request_timeout,
        ))
        .layer(TraceLayer::new_for_http().make_span_with(
            |request: &axum::http::Request<axum::body::Body>| {
                // Feed URLs carry a bearer secret. Keep it out of request logs.
                let path = request.uri().path();
                let uri = if path.starts_with("/feeds/search/") {
                    "/feeds/search/[redacted]"
                } else {
                    path
                };
                tracing::debug_span!(
                    "http.request",
                    method = %request.method(),
                    uri = %uri,
                    version = ?request.version()
                )
            },
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::auth::chrome,
        ))
}

/// Build the isolated replay application: only replay routes, no auth
/// middleware, request cookies stripped and response cookies never allowed.
pub fn build_replay_app(state: Arc<AppState>, settings: &ServeSettings) -> Router {
    localwayback_ui::content::replay_router(state.clone())
        .fallback(localwayback_ui::content::replay_fallback)
        .layer(middleware::from_fn(replay_origin_isolation))
        .layer(DefaultBodyLimit::max(settings.body_limit_bytes))
        .layer(RequestBodyLimitLayer::new(settings.body_limit_bytes))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            settings.request_timeout,
        ))
        .layer(TraceLayer::new_for_http().make_span_with(
            |request: &axum::http::Request<axum::body::Body>| {
                let path = request.uri().path();
                let uri = if path.starts_with("/r/") {
                    "/r/[redacted]"
                } else {
                    path
                };
                tracing::debug_span!(
                    "replay.request",
                    method = %request.method(),
                    uri = %uri,
                    version = ?request.version()
                )
            },
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
}

async fn replay_origin_isolation(mut request: Request, next: Next) -> Response {
    request.headers_mut().remove(header::COOKIE);
    localwayback_ui::content::attach_replay_origin(&mut request);
    let mut response = next.run(request).await;
    response.headers_mut().remove(header::SET_COOKIE);
    response
        .headers_mut()
        .remove(axum::http::HeaderName::from_static("set-cookie2"));
    response
}

async fn healthz(State(state): State<Arc<AppState>>) -> Response {
    state.metrics.healthz();
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "ok\n",
    )
        .into_response()
}

async fn readyz(State(state): State<Arc<AppState>>) -> Response {
    state.metrics.readyz();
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
    state.metrics.metrics_request();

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
        state.metrics.healthz_total(),
        state.metrics.readyz_total(),
        state.metrics.metrics_total(),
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
    if state.config.wayback.replay_enabled() {
        state.replay_secret().await.map_err(|err| {
            crate::ServerError::Io(std::io::Error::other(format!(
                "replay secret initialization failed: {err}"
            )))
        })?;
    }
    let app = build_app(state.clone(), &settings);
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|source| crate::ServerError::Bind {
            addr: addr.to_string(),
            source,
        })?;
    if !state.auth_enabled {
        warn!(
            "auth.enabled = false: single-operator mode, every caller acts as admin; \
             config validation only allows this on a loopback bind"
        );
    }
    if state.config.admin.enabled && !state.auth_enabled {
        warn!(
            "admin.enabled = true with auth.enabled = false: /api/v1/admin and \
             /admin are unauthenticated and every mutation is audited as actor \"admin\""
        );
    }
    info!(%addr, "HTTP server listening");

    let replay_task = if let Some(replay_addr) = state.config.wayback.replay_bind_addr() {
        if !state.config.wayback.replay_enabled() {
            None
        } else {
            let replay_app = build_replay_app(state.clone(), &settings);
            let replay_listener = TcpListener::bind(replay_addr).await.map_err(|source| {
                crate::ServerError::Bind {
                    addr: replay_addr.to_string(),
                    source,
                }
            })?;
            info!(%replay_addr, "replay HTTP server listening");
            let replay_settings = settings.clone();
            let replay_shutdown = shutdown.clone();
            Some(tokio::spawn(async move {
                serve_connections(
                    replay_app,
                    replay_listener,
                    replay_settings,
                    replay_shutdown,
                )
                .await
            }))
        }
    } else {
        None
    };

    let main_result = serve_connections(app, listener, settings, shutdown).await;
    if let Some(task) = replay_task {
        match task.await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return main_result.and(Err(err)),
            Err(err) => {
                return main_result.and(Err(crate::ServerError::Io(std::io::Error::other(
                    format!("replay listener task failed: {err}"),
                ))));
            }
        }
    }
    main_result
}

async fn serve_connections(
    app: Router,
    listener: TcpListener,
    settings: ServeSettings,
    shutdown: CancellationToken,
) -> crate::Result<()> {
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
                let peer_ip = peer.ip();
                let inner = hyper_util::service::TowerToHyperService::new(app.clone());
                let service = hyper::service::service_fn(
                    move |mut request: hyper::Request<hyper::body::Incoming>| {
                        request
                            .extensions_mut()
                            .insert(localwayback_auth::PeerAddr(peer_ip));
                        let inner = inner.clone();
                        async move { hyper::service::Service::call(&inner, request).await }
                    },
                );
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
    use axum::http::{HeaderMap, Request};
    use localwayback_core::config::{Config, DatabaseConfig};
    use localwayback_storage::StorageRouter;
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
        let config = Arc::new(config);
        (
            dir,
            AppState::new(pool, router, ingest, config, data_dir, false, None, None),
        )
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
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        assert_eq!(
            status,
            StatusCode::OK,
            "readyz body: {}",
            String::from_utf8_lossy(&body)
        );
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

    async fn probe_cookie_and_origin(
        headers: HeaderMap,
        origin: Option<axum::Extension<localwayback_ui::content::ReplayOrigin>>,
    ) -> Response {
        let cookie = headers
            .get(header::COOKIE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("none");
        let mut response = format!("cookie={cookie};origin={}", origin.is_some()).into_response();
        response
            .headers_mut()
            .insert(header::SET_COOKIE, HeaderValue::from_static("a=b"));
        response.headers_mut().insert(
            axum::http::HeaderName::from_static("set-cookie2"),
            HeaderValue::from_static("c=d"),
        );
        response
    }

    #[tokio::test]
    async fn replay_middleware_strips_request_cookie_and_response_set_cookie() {
        let app = Router::new()
            .route("/probe", get(probe_cookie_and_origin))
            .layer(middleware::from_fn(replay_origin_isolation));
        let response = app
            .oneshot(
                Request::get("/probe")
                    .header("cookie", "session=secret")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().get(header::SET_COOKIE).is_none());
        assert!(
            response.headers().get("set-cookie2").is_none(),
            "Set-Cookie2 must be stripped"
        );
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .expect("body");
        assert_eq!(
            String::from_utf8_lossy(&body),
            "cookie=none;origin=true",
            "cookie header must be stripped and ReplayOrigin attached"
        );
    }

    #[tokio::test]
    async fn replay_app_rejects_forged_and_expired_tokens() {
        let (_dir, state) = state().await;
        let settings = ServeSettings::from_config(&ServerConfig::default());
        let app = build_replay_app(state.clone(), &settings);
        let forged = Request::get("/r/forged/20000101000000if_/http://example.com/page")
            .body(Body::empty())
            .expect("request");
        let response = app.clone().oneshot(forged).await.expect("response");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let secret = state.replay_secret().await.expect("secret");
        let expired =
            localwayback_ia::mint_replay_token(&secret, "20000101000000", "http://example.com", 0);
        let uri = format!("/r/{expired}/20000101000000if_/http://example.com/page");
        let response = app
            .oneshot(Request::get(uri).body(Body::empty()).expect("request"))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn replay_app_fallback_requires_a_valid_archive_referer() {
        let (_dir, state) = state().await;
        let settings = ServeSettings::from_config(&ServerConfig::default());
        let app = build_replay_app(state, &settings);
        for (uri, referer) in [
            ("/api/data.json", None),
            ("/api/data.json", Some("http://evil.example/not-replay")),
            (
                "/api/data.json",
                Some("http://localhost:18421/web/not-a-ts/http://example.com/page"),
            ),
        ] {
            let mut builder = Request::get(uri);
            if let Some(referer) = referer {
                builder = builder.header("referer", referer);
            }
            let response = app
                .clone()
                .oneshot(builder.body(Body::empty()).expect("request"))
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{referer:?}");
        }
        let response = app
            .oneshot(
                Request::get("/api/data.json?x=1")
                    .header(
                        "referer",
                        "http://localhost:18421/web/20000101000000if_/http://example.com/page",
                    )
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            response
                .headers()
                .get(header::LOCATION)
                .and_then(|value| value.to_str().ok()),
            Some("/web/20000101000000if_/http://example.com/api/data.json%3Fx=1")
        );
    }

    #[tokio::test]
    async fn ui_router_has_no_replay_origin_routes() {
        let (_dir, state) = state().await;
        let ui = localwayback_ui::router(state);
        for uri in [
            "/r/token/20000101000000if_/http://example.com/page",
            "/__lw/replay.js",
        ] {
            let response = ui
                .clone()
                .oneshot(Request::get(uri).body(Body::empty()).expect("request"))
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
        }
    }
}
