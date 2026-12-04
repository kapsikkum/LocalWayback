//! Axum extractors that turn the request's resolved principal into a read
//! capability. The server middleware inserts an [`AuthPrincipal`] into the
//! request extensions; a request that never went through it is treated as an
//! anonymous reader, which is the safe default.

use std::convert::Infallible;

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use localwayback_core::Access;

use crate::principal::AuthPrincipal;

/// The caller's item-read capability.
#[derive(Debug, Clone, Copy)]
pub struct Viewer(pub Access);

impl<S: Send + Sync> FromRequestParts<S> for Viewer {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(
            parts
                .extensions
                .get::<AuthPrincipal>()
                .map(AuthPrincipal::access)
                .unwrap_or(Access::PUBLIC),
        ))
    }
}

/// The full resolved principal; anonymous (non-admin) when absent.
#[derive(Debug, Clone)]
pub struct Caller(pub AuthPrincipal);

impl<S: Send + Sync> FromRequestParts<S> for Caller {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(
            parts
                .extensions
                .get::<AuthPrincipal>()
                .cloned()
                .unwrap_or_else(|| AuthPrincipal::anonymous(false)),
        ))
    }
}
