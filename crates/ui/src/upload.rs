//! Upload page: progressive-enhancement form plus a streaming multipart
//! fallback for small files. The chunked `/api/v1/uploads` API is the primary
//! path; this handler never buffers a request body in memory.
//!
//! The streaming fallback lives in [`ingest_multipart`] so `/upload` and
//! `/ingest/files` share one implementation.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use askama::Template;
use axum::Router;
use axum::extract::multipart::Field;
use axum::extract::{Multipart, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::get;
use localwayback_app::AppState;
use localwayback_auth::{AuthPrincipal, Caller, Viewer};
use localwayback_core::Access;
use localwayback_core::repos::collections;
use localwayback_ingest::UploadActor;
use localwayback_ingest::sanitize_filename;
use localwayback_ingest::service::IngestRequest;
use serde::Deserialize;
use tokio::io::AsyncWriteExt;

use crate::view::{self, CollectionView};
use crate::web::theme;

#[derive(Deserialize)]
pub struct UploadQuery {
    theme: Option<String>,
    error: Option<String>,
}

#[derive(Template)]
#[template(path = "content/upload.html")]
struct UploadPage {
    theme: &'static str,
    nav: &'static str,
    collections: Vec<CollectionView>,
    max_bytes: u64,
    max_bytes_label: String,
    chunk_size: u64,
    chunk_size_label: String,
    error: Option<String>,
}

/// One multipart file field streamed to a private temp file.
pub(crate) struct StagedUpload {
    pub path: PathBuf,
    pub filename: String,
    pub claimed_mime: Option<String>,
    pub bytes: u64,
}

/// A failure the HTML handlers can render with their own chrome.
#[derive(Debug)]
pub(crate) struct UploadFailure {
    pub status: StatusCode,
    pub message: String,
}

impl UploadFailure {
    pub(crate) fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/upload", get(page).post(fallback_upload))
}

/// Stream a multipart file field to `<directory>/<random>.part` with `0600`.
///
/// The filename is sanitised before it reaches the filesystem or metadata. The
/// temp name never derives from it. If the field is missing a filename, empty,
/// or exceeds `max_bytes`, the partial file is removed before returning.
pub(crate) async fn stage_file_field(
    field: &mut Field<'_>,
    directory: &Path,
    max_bytes: u64,
) -> Result<StagedUpload, UploadFailure> {
    let filename = field.file_name().map(str::to_string).unwrap_or_default();
    let claimed_mime = field.content_type().map(str::to_string);
    if filename.is_empty() {
        return Err(UploadFailure::new(
            StatusCode::BAD_REQUEST,
            "the file field needs a filename",
        ));
    }
    if let Err(err) = tokio::fs::create_dir_all(directory).await {
        tracing::error!(error = %err, "could not create upload temp dir");
        return Err(UploadFailure::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not prepare temporary storage",
        ));
    }
    let path = directory.join(format!("{}.part", localwayback_core::ids::new_id()));
    let mut file = open_private(&path).await.map_err(|err| {
        tracing::error!(error = %err, "could not open upload temp file");
        UploadFailure::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not prepare temporary storage",
        )
    })?;

    let mut written: u64 = 0;
    loop {
        let chunk = match field.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(err) => {
                let _ = tokio::fs::remove_file(&path).await;
                return Err(UploadFailure::new(
                    StatusCode::BAD_REQUEST,
                    format!("could not read the upload: {err}"),
                ));
            }
        };
        written = written.saturating_add(chunk.len() as u64);
        if written > max_bytes {
            let _ = tokio::fs::remove_file(&path).await;
            return Err(UploadFailure::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!(
                    "the file exceeds the {} limit",
                    view::format_bytes(i64::try_from(max_bytes).unwrap_or(i64::MAX))
                ),
            ));
        }
        if let Err(err) = file.write_all(&chunk).await {
            let _ = tokio::fs::remove_file(&path).await;
            tracing::error!(error = %err, "could not write upload temp file");
            return Err(UploadFailure::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not store the upload",
            ));
        }
    }
    if let Err(err) = file.flush().await {
        tracing::error!(error = %err, "could not flush upload temp file");
    }
    if written == 0 {
        let _ = tokio::fs::remove_file(&path).await;
        return Err(UploadFailure::new(
            StatusCode::BAD_REQUEST,
            "the uploaded file is empty",
        ));
    }
    Ok(StagedUpload {
        path,
        filename: sanitize_filename(&filename).display,
        claimed_mime,
        bytes: written,
    })
}

async fn open_private(path: &Path) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path).await
}

/// Ingest a small multipart upload: one `file`, optional `title`, `collection`
/// (slug) and comma-separated `tags`. Returns the new item id.
pub(crate) async fn ingest_multipart(
    state: &AppState,
    access: Access,
    principal: &AuthPrincipal,
    mut multipart: Multipart,
) -> Result<String, UploadFailure> {
    let max_direct = state.config.uploads.max_direct_bytes;
    let directory = state.data_dir.join("tmp").join("fallback");
    let mut collection_id = None;
    let mut tags_input = String::new();
    let mut title = None;
    let mut staged: Option<StagedUpload> = None;

    loop {
        let mut field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(err) => {
                if let Some(staged) = staged.as_ref() {
                    let _ = tokio::fs::remove_file(&staged.path).await;
                }
                return Err(UploadFailure::new(
                    StatusCode::BAD_REQUEST,
                    format!("malformed multipart body: {err}"),
                ));
            }
        };
        let name = field.name().unwrap_or_default().to_string();
        match name.as_str() {
            "file" => {
                let next = match stage_file_field(&mut field, &directory, max_direct).await {
                    Ok(staged) => staged,
                    Err(err) => {
                        if let Some(staged) = staged.as_ref() {
                            let _ = tokio::fs::remove_file(&staged.path).await;
                        }
                        return Err(err);
                    }
                };
                if let Some(old) = staged.replace(next) {
                    let _ = tokio::fs::remove_file(&old.path).await;
                }
            }
            "collection" => {
                let value = field.text().await.unwrap_or_default();
                if !value.trim().is_empty() {
                    match collections::get_visible_by_slug(&state.pool, value.trim(), access).await
                    {
                        Ok(Some(found)) => collection_id = Some(found.id),
                        Ok(None) => {
                            if let Some(staged) = staged.as_ref() {
                                let _ = tokio::fs::remove_file(&staged.path).await;
                            }
                            return Err(UploadFailure::new(
                                StatusCode::UNPROCESSABLE_ENTITY,
                                format!("collection {:?} does not exist", value.trim()),
                            ));
                        }
                        Err(err) => {
                            tracing::error!(error = %err, "collection lookup failed");
                        }
                    }
                }
            }
            "tags" => tags_input = field.text().await.unwrap_or_default(),
            "title" => {
                let value = field.text().await.unwrap_or_default();
                if !value.trim().is_empty() {
                    title = Some(value.trim().to_string());
                }
            }
            _ => {
                let _ = field.bytes().await;
            }
        }
    }

    let Some(staged) = staged else {
        return Err(UploadFailure::new(
            StatusCode::BAD_REQUEST,
            "choose a file to upload",
        ));
    };

    let tags: Vec<String> = tags_input
        .split(',')
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .map(str::to_string)
        .collect();
    let request = IngestRequest {
        filename: staged.filename.clone(),
        claimed_mime: staged.claimed_mime.clone(),
        title,
        collection_id,
        tags,
        size_hint: Some(staged.bytes),
        actor: principal.actor_name(),
        ..IngestRequest::new("placeholder")
    };

    let actor = UploadActor::user(
        principal.user_id.clone(),
        principal.actor_name(),
        principal.is_admin(),
    );
    let result = match tokio::fs::File::open(&staged.path).await {
        Ok(file) => {
            let reader: localwayback_storage::BlobReader = Box::pin(file);
            state
                .ingest
                .ingest_direct_for(reader, request, &actor)
                .await
        }
        Err(err) => {
            let _ = tokio::fs::remove_file(&staged.path).await;
            tracing::error!(error = %err, "could not reopen upload temp file");
            return Err(UploadFailure::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not read the stored upload",
            ));
        }
    };
    let _ = tokio::fs::remove_file(&staged.path).await;

    match result {
        Ok(outcome) => Ok(outcome.item_id),
        Err(err) => {
            let status = match &err {
                localwayback_ingest::IngestError::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
                localwayback_ingest::IngestError::QuotaExceeded(_) => {
                    StatusCode::PAYLOAD_TOO_LARGE
                }
                localwayback_ingest::IngestError::BlockedBlob(_) => {
                    StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS
                }
                localwayback_ingest::IngestError::InvalidFilename(_)
                | localwayback_ingest::IngestError::InvalidTag(_)
                | localwayback_ingest::IngestError::CollectionNotFound(_) => {
                    StatusCode::UNPROCESSABLE_ENTITY
                }
                other => {
                    tracing::error!(error = %other, "fallback ingest failed");
                    StatusCode::INTERNAL_SERVER_ERROR
                }
            };
            Err(UploadFailure::new(status, err.to_string()))
        }
    }
}

async fn page(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    headers: HeaderMap,
    Query(query): Query<UploadQuery>,
) -> Response {
    let collections = match collections::list_with_counts(&state.pool, access).await {
        Ok(rows) => rows
            .iter()
            .map(CollectionView::from_summary)
            .collect::<Vec<_>>(),
        Err(err) => {
            tracing::error!(error = %err, "could not list collections for upload page");
            Vec::new()
        }
    };
    render(
        &headers,
        query.theme.as_deref(),
        collections,
        query.error,
        StatusCode::OK,
        state.config.uploads.max_direct_bytes,
        state.config.uploads.chunk_size_bytes,
    )
}

#[allow(clippy::too_many_arguments)]
fn render(
    headers: &HeaderMap,
    requested: Option<&str>,
    collections: Vec<CollectionView>,
    error: Option<String>,
    status: StatusCode,
    max_bytes: u64,
    chunk_size: u64,
) -> Response {
    let page = UploadPage {
        theme: theme::resolve(headers, requested),
        nav: "ingest",
        collections,
        max_bytes,
        max_bytes_label: view::format_bytes(i64::try_from(max_bytes).unwrap_or(i64::MAX)),
        chunk_size,
        chunk_size_label: view::format_bytes(i64::try_from(chunk_size).unwrap_or(i64::MAX)),
        error,
    };
    let mut response = match page.render() {
        Ok(body) => Html(body).into_response(),
        Err(err) => {
            tracing::error!(error = %err, "upload template failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "template rendering failed\n",
            )
                .into_response()
        }
    };
    *response.status_mut() = status;
    response
}

async fn fallback_upload(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Caller(principal): Caller,
    headers: HeaderMap,
    multipart: Multipart,
) -> Response {
    let max_direct = state.config.uploads.max_direct_bytes;
    match ingest_multipart(&state, access, &principal, multipart).await {
        Ok(item_id) => Redirect::to(&format!("/items/{item_id}")).into_response(),
        Err(err) => render(
            &headers,
            None,
            Vec::new(),
            Some(err.message),
            err.status,
            max_direct,
            state.config.uploads.chunk_size_bytes,
        ),
    }
}
