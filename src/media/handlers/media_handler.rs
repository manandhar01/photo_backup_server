use axum::{
    extract::{Multipart, Path, State},
    response::Response,
    Extension, Json,
};
use hyper::{HeaderMap, StatusCode};
use std::sync::Arc;
use tokio::fs;

use crate::app::AppState;
use crate::errors::app_error::AppError;
use crate::media::{
    dtos::{
        CheckHashesPayloadDto, CheckHashesResponseDto, MediaDetailResponseDto,
        MediaDownloadPayloadDto, MediaListPayloadDto, MediaListResponseDto, UploadResponseDto,
        MAX_HASHES_PER_REQUEST,
    },
    enums::media_type_enum::MediaTypeEnum,
    models::{MediaMetadataModel, MediaModel},
    services::{
        DownloadService, FileService, MediaMetadataService, MediaService, PhotoService,
        UploadService, VideoService,
    },
};
use crate::user::models::UserModel;

const THUMBNAIL_WIDTH: u32 = 400;

/// Loads media owned by `user`; anything else (missing, deleted, someone else's) is 404.
async fn owned_media(state: &AppState, id: i32, user: &UserModel) -> Result<MediaModel, AppError> {
    MediaService::check_media_access(&state.db, id, user.id)
        .await
        .map_err(|e| match e {
            sqlx::Error::RowNotFound => AppError::NotFound("Media not found".into()),
            other => other.into(),
        })
}

async fn optional_metadata(
    state: &AppState,
    media_id: i32,
) -> Result<Option<MediaMetadataModel>, AppError> {
    match MediaMetadataService::get_metadata_for_media(&state.db, media_id).await {
        Ok(metadata) => Ok(Some(metadata)),
        Err(sqlx::Error::RowNotFound) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub async fn upload_chunk(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    multipart: Multipart,
) -> Result<Json<UploadResponseDto>, AppError> {
    UploadService::upload_chunk(&state, &user, multipart).await
}

pub async fn download_chunk(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Path(id): Path<i32>,
    Json(payload): Json<MediaDownloadPayloadDto>,
) -> Result<Response, AppError> {
    let media = owned_media(&state, id, &user).await?;

    let (body, bytes_read, file_size) =
        DownloadService::download_chunk(&media.filepath, &payload).await?;

    Response::builder()
        .header("Content-Type", "application/octet-stream")
        .header(
            "Content-Range",
            format!(
                "bytes {}-{}/{}",
                payload.offset,
                payload.offset + bytes_read as u64 - 1,
                file_size
            ),
        )
        .body(body)
        .map_err(|_| AppError::internal())
}

pub async fn get_thumbnail(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Path(id): Path<i32>,
) -> Result<Response, AppError> {
    let media = owned_media(&state, id, &user).await?;

    if media.media_type == MediaTypeEnum::Unknown {
        return Err(AppError::NotFound("Thumbnail not found".into()));
    }

    let thumbnail_path = FileService::thumbnail_path(&state.upload_dir, &user, &media.filename)?;

    if !fs::try_exists(&thumbnail_path).await? {
        match media.media_type {
            MediaTypeEnum::Photo => {
                let metadata = optional_metadata(&state, media.id).await?;
                PhotoService::generate_photo_thumbnail(
                    &media.filepath,
                    thumbnail_path.clone(),
                    THUMBNAIL_WIDTH,
                    expected_dims(&metadata),
                )
                .await?;
            }
            MediaTypeEnum::Video => {
                VideoService::generate_video_thumbnail(
                    &media.filepath,
                    thumbnail_path.clone(),
                    THUMBNAIL_WIDTH,
                )
                .await?;
            }
            MediaTypeEnum::Unknown => unreachable!(),
        }
    }

    DownloadService::download_thumbnail(&thumbnail_path).await
}

fn expected_dims(metadata: &Option<MediaMetadataModel>) -> Option<(u32, u32)> {
    metadata
        .as_ref()
        .and_then(|m| PhotoService::expected_dims(m.width, m.height))
}

/// A photo in a form every browser can display: the original for JPEG, PNG
/// etc., otherwise (e.g. HEIC) a cached JPEG conversion.
pub async fn get_preview(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Path(id): Path<i32>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let media = owned_media(&state, id, &user).await?;

    if media.media_type != MediaTypeEnum::Photo {
        return Err(AppError::NotFound("Preview not found".into()));
    }

    let metadata = optional_metadata(&state, media.id).await?;
    let mime_type = metadata
        .as_ref()
        .and_then(|m| m.mime_type.clone())
        .unwrap_or_default();

    if PhotoService::is_browser_displayable(&mime_type) {
        return DownloadService::stream_media(media, metadata, headers).await;
    }

    let preview_path = FileService::preview_path(&state.upload_dir, &user, &media.filename)?;

    if !fs::try_exists(&preview_path).await? {
        PhotoService::generate_photo_preview(
            &media.filepath,
            preview_path.clone(),
            expected_dims(&metadata),
        )
        .await?;
    }

    DownloadService::serve_file(&preview_path, "image/jpeg").await
}

pub async fn stream_media(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Path(id): Path<i32>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let media = owned_media(&state, id, &user).await?;
    let metadata = optional_metadata(&state, media.id).await?;

    DownloadService::stream_media(media, metadata, headers).await
}

pub async fn get_media_list(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Json(payload): Json<MediaListPayloadDto>,
) -> Result<Json<MediaListResponseDto>, AppError> {
    Ok(Json(
        MediaService::media_list(&state.db, user.id, payload).await?,
    ))
}

pub async fn get_media_detail(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Path(id): Path<i32>,
) -> Result<Json<MediaDetailResponseDto>, AppError> {
    let media = owned_media(&state, id, &user).await?;
    let metadata = optional_metadata(&state, media.id).await?;

    Ok(Json((media, metadata).into()))
}

/// Soft-deletes the media row, then removes the stored file and its thumbnail.
pub async fn delete_media(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Path(id): Path<i32>,
) -> Result<StatusCode, AppError> {
    let media = owned_media(&state, id, &user).await?;

    if !MediaService::soft_delete(&state.db, media.id, user.id).await? {
        return Err(AppError::NotFound("Media not found".into()));
    }

    let thumbnail_path = FileService::thumbnail_path(&state.upload_dir, &user, &media.filename)?;

    let preview_path = FileService::preview_path(&state.upload_dir, &user, &media.filename)?;

    for path in [
        std::path::PathBuf::from(&media.filepath),
        thumbnail_path,
        preview_path,
    ] {
        if let Err(e) = fs::remove_file(&path).await {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(
                    "Failed to remove {} for media {}: {e}",
                    path.display(),
                    media.id
                );
            }
        }
    }

    Ok(StatusCode::NO_CONTENT)
}

/// Tells a client which files (by SHA-256) are already backed up, so it can
/// skip uploading them.
pub async fn check_hashes(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Json(payload): Json<CheckHashesPayloadDto>,
) -> Result<Json<CheckHashesResponseDto>, AppError> {
    if payload.hashes.len() > MAX_HASHES_PER_REQUEST {
        return Err(AppError::BadRequest(format!(
            "At most {MAX_HASHES_PER_REQUEST} hashes per request"
        )));
    }

    let is_sha256_hex = |h: &str| {
        h.len() == 64
            && h.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };

    if let Some(bad) = payload.hashes.iter().find(|h| !is_sha256_hex(h)) {
        return Err(AppError::BadRequest(format!(
            "Not a lowercase hex SHA-256: {}",
            bad.chars().take(80).collect::<String>()
        )));
    }

    let existing = MediaService::find_existing_hashes(&state.db, user.id, &payload.hashes).await?;

    Ok(Json(CheckHashesResponseDto { existing }))
}
