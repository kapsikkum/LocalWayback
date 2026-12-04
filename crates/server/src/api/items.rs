//! Item REST handlers.

use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Multipart, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use localwayback_auth::{AuthPrincipal, Caller, RequiredAccess, Viewer};
use localwayback_core::repos::collections::CollectionRecord;
use localwayback_core::repos::items::{self, ItemFilter, ItemPage, ItemRecord};
use localwayback_core::repos::{collections, tags};
use localwayback_ingest::{IngestRequest, UploadActor, sanitize_filename};
use localwayback_storage::BlobReader;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::AsyncWriteExt;

use crate::AppState;
use crate::api::{
    ApiError, ApiResult, item_or_404, parse_media_kind, parse_origin, parse_time_ms,
    parse_visibility, resolve_collection, tag_strings,
};

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    pub limit: Option<i64>,
    pub cursor: Option<String>,
    pub origin: Option<String>,
    pub media_kind: Option<String>,
    pub collection: Option<String>,
    pub tag: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
}

pub async fn list(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<ItemPage>> {
    let collection_id = match &query.collection {
        Some(value) if !value.is_empty() => Some(resolve_collection(&state.pool, value).await?),
        _ => None,
    };
    let tag = query.tag.as_deref().map(|value| {
        let (namespace, tag_value) = tags::split_tag(value);
        (namespace.to_string(), tag_value.to_string())
    });
    let filter = ItemFilter {
        origin: query.origin.as_deref().map(parse_origin).transpose()?,
        media_kind: query
            .media_kind
            .as_deref()
            .map(parse_media_kind)
            .transpose()?,
        collection_id,
        tag,
        from_ms: query.from.as_deref().map(parse_time_ms).transpose()?,
        to_ms: query.to.as_deref().map(parse_time_ms).transpose()?,
    };
    let cursor = query
        .cursor
        .as_deref()
        .map(items::decode_cursor)
        .transpose()?;
    let page = items::list(
        &state.pool,
        &filter,
        cursor,
        query.limit.unwrap_or(50),
        access,
    )
    .await?;
    Ok(Json(page))
}

#[derive(Debug, Serialize)]
pub struct ItemDetail {
    #[serde(flatten)]
    pub item: ItemRecord,
    pub tags: Vec<String>,
    pub collections: Vec<CollectionRecord>,
}

pub async fn detail(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Path(id): Path<String>,
) -> ApiResult<Json<ItemDetail>> {
    let item = item_or_404(&state, &id, access).await?;
    let tags = tag_strings(tags::for_item(&state.pool, &id).await?);
    let collections = collections::for_item(&state.pool, &id).await?;
    Ok(Json(ItemDetail {
        item,
        tags,
        collections,
    }))
}

#[derive(Debug, Deserialize)]
pub struct UpdateBody {
    pub title: Option<String>,
    pub description: Option<String>,
    pub visibility: Option<String>,
}

/// Curators and admins (and the auth-disabled operator) may change any item.
/// An uploader may change only an item they created.
async fn require_item_editor(
    state: &AppState,
    principal: &AuthPrincipal,
    id: &str,
) -> ApiResult<()> {
    if principal.is_admin() || principal.allows(RequiredAccess::Curate) {
        return Ok(());
    }
    let owner = items::created_by(&state.pool, id).await?;
    match (owner.as_deref(), principal.user_id.as_deref()) {
        (Some(owner), Some(user)) if owner == user => Ok(()),
        _ => Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "Forbidden",
            "only the uploader of this item or a curator may change it",
        )),
    }
}

pub async fn update(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Caller(principal): Caller,
    Path(id): Path<String>,
    Json(body): Json<UpdateBody>,
) -> ApiResult<Json<ItemDetail>> {
    if let Some(title) = &body.title
        && (title.trim().is_empty() || title.chars().count() > 1024)
    {
        return Err(ApiError::bad_request("title must be 1..=1024 characters"));
    }
    if let Some(description) = &body.description
        && description.chars().count() > 65_536
    {
        return Err(ApiError::bad_request("description is too long"));
    }
    let visibility = match body.visibility.as_deref() {
        Some(value) => Some(parse_visibility(value)?),
        None => None,
    };

    item_or_404(&state, &id, access).await?;
    require_item_editor(&state, &principal, &id).await?;
    let updated = items::update(
        &state.pool,
        &id,
        body.title.as_deref(),
        body.description.as_deref(),
        visibility.as_deref(),
    )
    .await?;
    if updated.is_none() {
        return Err(ApiError::not_found(format!("item {id}")));
    }

    let item = item_or_404(&state, &id, access).await?;
    let tags = tag_strings(tags::for_item(&state.pool, &id).await?);
    let collections = collections::for_item(&state.pool, &id).await?;
    Ok(Json(ItemDetail {
        item,
        tags,
        collections,
    }))
}

pub async fn delete(
    State(state): State<Arc<AppState>>,
    Viewer(access): Viewer,
    Caller(principal): Caller,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    item_or_404(&state, &id, access).await?;
    require_item_editor(&state, &principal, &id).await?;
    items::soft_delete(&state.pool, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn pin(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    items::set_pinned(&state.pool, &id, true).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn unpin(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    items::set_pinned(&state.pool, &id, false).await?;
    Ok(StatusCode::NO_CONTENT)
}

struct DirectUpload {
    filename: String,
    content_type: Option<String>,
    path: PathBuf,
    size: u64,
}

/// Small-file direct upload (`multipart/form-data`). The `file` field must be
/// last so text fields are available before the file is consumed. The field is
/// streamed to a private temp file (bounded by `uploads.max_direct_bytes`), then
/// ingested through the same pipeline as chunked uploads.
pub async fn create(
    State(state): State<Arc<AppState>>,
    Caller(principal): Caller,
    mut multipart: Multipart,
) -> ApiResult<Response> {
    let mut title: Option<String> = None;
    let mut claimed_mime: Option<String> = None;
    let mut collection: Option<String> = None;
    let mut tag_list: Vec<String> = Vec::new();
    let mut uploaded: Option<DirectUpload> = None;

    let direct_dir = state.data_dir.join("tmp").join("direct");
    tokio::fs::create_dir_all(&direct_dir)
        .await
        .map_err(ApiError::from)?;

    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|err| ApiError::bad_request(format!("invalid multipart body: {err}")))?
    {
        let name = field.name().unwrap_or_default().to_string();
        if name == "file" {
            let filename = field.file_name().unwrap_or("upload.bin").to_string();
            let content_type = field.content_type().map(str::to_string);
            let temp_path = direct_dir.join(format!("{}.part", localwayback_core::ids::new_id()));
            let limit = state.ingest.uploads_config().max_direct_bytes;

            let result: ApiResult<DirectUpload> = async {
                let create_path = temp_path.clone();
                let std_file =
                    tokio::task::spawn_blocking(move || create_private_file(&create_path))
                        .await
                        .map_err(|err| {
                            ApiError::new(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "Internal",
                                err.to_string(),
                            )
                        })?
                        .map_err(ApiError::from)?;
                let mut file = tokio::fs::File::from_std(std_file);
                let mut size = 0u64;
                while let Some(chunk) = field
                    .chunk()
                    .await
                    .map_err(|err| ApiError::bad_request(format!("invalid file part: {err}")))?
                {
                    size = size.saturating_add(chunk.len() as u64);
                    if size > limit {
                        return Err(ApiError::new(
                            StatusCode::PAYLOAD_TOO_LARGE,
                            "Payload Too Large",
                            "direct upload exceeds the configured limit",
                        ));
                    }
                    file.write_all(&chunk).await.map_err(ApiError::from)?;
                }
                file.flush().await.map_err(ApiError::from)?;
                file.sync_all().await.map_err(ApiError::from)?;
                drop(file);
                Ok(DirectUpload {
                    filename,
                    content_type,
                    path: temp_path.clone(),
                    size,
                })
            }
            .await;

            match result {
                Ok(upload) => {
                    uploaded = Some(upload);
                    break;
                }
                Err(err) => {
                    let _ = tokio::fs::remove_file(&temp_path).await;
                    return Err(err);
                }
            }
        }

        let value = field
            .text()
            .await
            .map_err(|err| ApiError::bad_request(format!("invalid multipart field: {err}")))?;
        match name.as_str() {
            "title" => title = Some(value),
            "claimed_mime" | "content_type" => claimed_mime = Some(value),
            "collection" => collection = Some(value),
            "tags" => {
                for tag in value.split(',') {
                    let tag = tag.trim();
                    if !tag.is_empty() {
                        tag_list.push(tag.to_string());
                    }
                }
            }
            _ => {}
        }
    }

    let Some(upload) = uploaded else {
        return Err(ApiError::bad_request(
            "multipart body must contain a `file` field as its last part",
        ));
    };
    if let Some(value) = &title
        && (value.trim().is_empty() || value.chars().count() > 1024)
    {
        let _ = tokio::fs::remove_file(&upload.path).await;
        return Err(ApiError::bad_request("title must be 1..=1024 characters"));
    }

    let collection_id = match collection.as_deref() {
        Some(value) if !value.trim().is_empty() => {
            match resolve_collection(&state.pool, value).await {
                Ok(id) => Some(id),
                Err(err) => {
                    let _ = tokio::fs::remove_file(&upload.path).await;
                    return Err(err);
                }
            }
        }
        _ => None,
    };

    let file = tokio::fs::File::open(&upload.path)
        .await
        .map_err(ApiError::from)?;
    let reader: BlobReader = Box::pin(file);
    let sanitized = sanitize_filename(&upload.filename);
    let request = IngestRequest {
        title,
        collection_id,
        tags: tag_list,
        claimed_mime: claimed_mime.or(upload.content_type),
        size_hint: Some(upload.size),
        actor: principal.actor_name(),
        ..IngestRequest::new(sanitized.display)
    };
    let actor = UploadActor::user(
        principal.user_id.clone(),
        principal.actor_name(),
        principal.is_admin(),
    );
    let result = state
        .ingest
        .ingest_direct_for(reader, request, &actor)
        .await;
    let _ = tokio::fs::remove_file(&upload.path).await;
    let outcome = result?;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "item_id": outcome.item_id,
            "blob_hash": outcome.blob_hash,
            "size_bytes": outcome.size_bytes,
            "deduplicated": outcome.deduplicated,
            "detected": outcome.detected,
        })),
    )
        .into_response())
}

fn create_private_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}
