//! LocalWayback server-rendered archive UI.
//!
//! Reader screens are driven by the real repositories through the shared
//! `AppState`. Admin screens use `localwayback-admin`; content screens still
//! render fixture data and are isolated in `content.rs` until their backends land.

pub mod account;
pub mod admin;
pub mod auth;
pub mod content;
pub mod fixtures;
pub mod routes;
pub mod torrents;
pub mod upload;
pub mod view;
pub mod web;

use std::sync::Arc;

use axum::Router;
use axum::routing::get;
use localwayback_app::AppState;

pub use routes::fallback;

/// Build the HTML router. Callers mount this beside the JSON API.
pub fn router(state: Arc<AppState>) -> Router {
    routes::router()
        .merge(torrents::router())
        .with_state(state.clone())
        .merge(auth::router().with_state(state.clone()))
        .merge(account::router(state.clone()))
        .merge(admin::router(state.clone()))
        .merge(content::router_with_state(state.clone()))
        .merge(upload::router().with_state(state.clone()))
        .route("/static/{*path}", get(web::assets::serve))
        .fallback(fallback)
        .layer(axum::middleware::from_fn(web::security_headers))
}
