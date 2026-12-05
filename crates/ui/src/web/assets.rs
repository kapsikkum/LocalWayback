//! Embedded static assets. No filesystem access at runtime.
//!
//! `/static/{*path}` serves the `static/` tree with a revalidating cache and a
//! deterministic ETag (FNV-1a over the bytes, so restarts keep the ETag).

use axum::body::Body;
use axum::extract::Path;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, ETAG, IF_NONE_MATCH};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use rust_embed::Embed;

#[derive(Embed)]
#[folder = "static/"]
struct Assets;

pub async fn serve(Path(path): Path<String>, headers: HeaderMap) -> Response {
    let Some(file) = Assets::get(&path) else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let etag = format!("\"{:016x}\"", fnv1a(&file.data));
    if let Some(inm) = headers.get(IF_NONE_MATCH).and_then(|v| v.to_str().ok())
        && inm.split(',').any(|candidate| candidate.trim() == etag)
    {
        return (
            StatusCode::NOT_MODIFIED,
            [(
                ETAG,
                HeaderValue::from_str(&etag).unwrap_or(HeaderValue::from_static("")),
            )],
        )
            .into_response();
    }

    let mime = mime_guess::from_path(&path)
        .first_or_octet_stream()
        .to_string();

    let mut response = Body::from(file.data.into_owned()).into_response();
    let head = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&mime) {
        head.insert(CONTENT_TYPE, value);
    }
    head.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=0, must-revalidate"),
    );
    if let Ok(value) = HeaderValue::from_str(&etag) {
        head.insert(ETAG, value);
    }
    response
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv_is_deterministic() {
        assert_eq!(fnv1a(b"localwayback"), fnv1a(b"localwayback"));
        assert_ne!(fnv1a(b"localwayback"), fnv1a(b"localwaybacK"));
    }
}
