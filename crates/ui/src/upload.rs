//! Upload page: progressive-enhancement form plus a streaming multipart
//! fallback for small files. The chunked `/api/v1/uploads` API is the primary
//! path; this handler never buffers a request body in memory.

use std::sync::Arc;

use askama::Template;
use axum::Router;
use axum::extract::{Multipart, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::get;
use localwayback_app::AppState;
use localwayback_auth::{Caller, Viewer};
use localwayback_core::repos::collections;
use localwayback_ingest::UploadActor;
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

pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/upload", get(page).post(fallback_upload))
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
    mut multipart: Multipart,
) -> Response {
    let max_direct = state.config.uploads.max_direct_bytes;
    let mut collection_id = None;
    let mut tags_input = String::new();
    let mut title = None;
    let mut filename = None;
    let mut claimed_mime = None;
    let mut temp_path = None;
    let mut written: u64 = 0;

    while let Some(mut field) = match multipart.next_field().await {
        Ok(field) => field,
        Err(err) => {
            return render(
                &headers,
                None,
                Vec::new(),
                Some(format!("malformed multipart body: {err}")),
                StatusCode::BAD_REQUEST,
                max_direct,
                state.config.uploads.chunk_size_bytes,
            );
        }
    } {
        let name = field.name().unwrap_or_default().to_string();
        match name.as_str() {
            "file" => {
                filename = field.file_name().map(str::to_string);
                claimed_mime = field.content_type().map(str::to_string);
                let directory = state.data_dir.join("tmp").join("fallback");
                if let Err(err) = tokio::fs::create_dir_all(&directory).await {
                    tracing::error!(error = %err, "could not create fallback temp dir");
                    return render(
                        &headers,
                        None,
                        Vec::new(),
                        Some("could not prepare temporary storage".to_string()),
                        StatusCode::INTERNAL_SERVER_ERROR,
                        max_direct,
                        state.config.uploads.chunk_size_bytes,
                    );
                }
                let path = directory.join(format!("{}.part", localwayback_core::ids::new_id()));
                let mut file = match tokio::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .await
                {
                    Ok(file) => file,
                    Err(err) => {
                        tracing::error!(error = %err, "could not open fallback temp file");
                        return render(
                            &headers,
                            None,
                            Vec::new(),
                            Some("could not prepare temporary storage".to_string()),
                            StatusCode::INTERNAL_SERVER_ERROR,
                            max_direct,
                            state.config.uploads.chunk_size_bytes,
                        );
                    }
                };
                temp_path = Some(path);
                while let Some(chunk) = match field.chunk().await {
                    Ok(chunk) => chunk,
                    Err(err) => {
                        if let Some(path) = &temp_path {
                            let _ = tokio::fs::remove_file(path).await;
                        }
                        return render(
                            &headers,
                            None,
                            Vec::new(),
                            Some(format!("could not read the upload: {err}")),
                            StatusCode::BAD_REQUEST,
                            max_direct,
                            state.config.uploads.chunk_size_bytes,
                        );
                    }
                } {
                    written = written.saturating_add(chunk.len() as u64);
                    if written > max_direct {
                        if let Some(path) = &temp_path {
                            let _ = tokio::fs::remove_file(path).await;
                        }
                        return render(
                            &headers,
                            None,
                            Vec::new(),
                            Some(format!(
                                "the server-side fallback accepts files up to {}; use the resumable uploader",
                                view::format_bytes(max_direct as i64)
                            )),
                            StatusCode::PAYLOAD_TOO_LARGE,
                            max_direct,
                            state.config.uploads.chunk_size_bytes,
                        );
                    }
                    if let Err(err) = file.write_all(&chunk).await {
                        if let Some(path) = &temp_path {
                            let _ = tokio::fs::remove_file(path).await;
                        }
                        tracing::error!(error = %err, "could not write fallback temp file");
                        return render(
                            &headers,
                            None,
                            Vec::new(),
                            Some("could not store the upload".to_string()),
                            StatusCode::INTERNAL_SERVER_ERROR,
                            max_direct,
                            state.config.uploads.chunk_size_bytes,
                        );
                    }
                }
                if let Err(err) = file.flush().await {
                    tracing::error!(error = %err, "could not flush fallback temp file");
                }
            }
            "collection" => {
                let value = field.text().await.unwrap_or_default();
                if !value.trim().is_empty() {
                    match collections::get_visible_by_slug(&state.pool, value.trim(), access).await
                    {
                        Ok(Some(found)) => collection_id = Some(found.id),
                        Ok(None) => {
                            if let Some(path) = &temp_path {
                                let _ = tokio::fs::remove_file(path).await;
                            }
                            return render(
                                &headers,
                                None,
                                Vec::new(),
                                Some(format!("collection {:?} does not exist", value.trim())),
                                StatusCode::UNPROCESSABLE_ENTITY,
                                max_direct,
                                state.config.uploads.chunk_size_bytes,
                            );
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

    let (Some(path), Some(filename)) = (temp_path, filename) else {
        return render(
            &headers,
            None,
            Vec::new(),
            Some("choose a file to upload".to_string()),
            StatusCode::BAD_REQUEST,
            max_direct,
            state.config.uploads.chunk_size_bytes,
        );
    };

    let tags: Vec<String> = tags_input
        .split(',')
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .map(str::to_string)
        .collect();
    let request = IngestRequest {
        filename,
        claimed_mime,
        title,
        collection_id,
        tags,
        size_hint: Some(written),
        actor: principal.actor_name(),
        ..IngestRequest::new("placeholder")
    };

    let actor = UploadActor::user(
        principal.user_id.clone(),
        principal.actor_name(),
        principal.is_admin(),
    );
    let file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(err) => {
            let _ = tokio::fs::remove_file(&path).await;
            tracing::error!(error = %err, "could not reopen fallback temp file");
            return render(
                &headers,
                None,
                Vec::new(),
                Some("could not read the stored upload".to_string()),
                StatusCode::INTERNAL_SERVER_ERROR,
                max_direct,
                state.config.uploads.chunk_size_bytes,
            );
        }
    };
    let reader: localwayback_storage::BlobReader = Box::pin(file);
    let outcome = match state
        .ingest
        .ingest_direct_for(reader, request, &actor)
        .await
    {
        Ok(outcome) => outcome,
        Err(err) => {
            let _ = tokio::fs::remove_file(&path).await;
            let status = match &err {
                localwayback_ingest::IngestError::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
                localwayback_ingest::IngestError::QuotaExceeded(_) => StatusCode::PAYLOAD_TOO_LARGE,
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
            return render(
                &headers,
                None,
                Vec::new(),
                Some(err.to_string()),
                status,
                max_direct,
                state.config.uploads.chunk_size_bytes,
            );
        }
    };
    let _ = tokio::fs::remove_file(&path).await;
    Redirect::to(&format!("/items/{}", outcome.item_id)).into_response()
}
