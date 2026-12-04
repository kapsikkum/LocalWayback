//! LocalWayback preview UI crate.
//!
//! Reader screens are server-rendered with Askama over static fixtures. Admin
//! and content areas live in `src/admin.rs` / `src/content.rs` (other workers)
//! and merge into `app()` later.

pub mod admin;
pub mod content;
pub mod fixtures;
pub mod routes;
pub mod web;

use axum::routing::get;
use axum::{Router, middleware};

pub fn app() -> Router {
    routes::router()
        .merge(admin::router())
        .merge(content::router())
        .route("/static/{*path}", get(web::assets::serve))
        .fallback(routes::fallback)
        .layer(middleware::from_fn(web::security_headers))
}
