use axum::{
    extract::{Multipart, Path, State},
    response::Response,
    Extension, Json,
};
use hyper::HeaderMap;
use std::sync::Arc;
use tokio::fs;

use crate::app::AppState;
use crate::errors::app_error::AppError;
use crate::media::{
    dtos::{
        MediaDetailResponseDto, MediaDownloadPayloadDto, MediaListPayloadDto, MediaListResponseDto,
        UploadResponseDto,
    },
    enums::media_type_enum::MediaTypeEnum,
    models::{MediaMetadataModel, MediaModel},
    services::{
        DownloadService, MediaMetadataService, MediaService, PhotoService, UploadService,
        VideoService,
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
    UploadService::upload_chunk(&state.db, &user, multipart).await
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

    let stem = std::path::Path::new(&media.filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(AppError::internal)?;

    let mut thumbnail_path = format!("./uploads/{}/thumbnails/{}.webp", user.uuid, stem);

    if !fs::try_exists(&thumbnail_path).await? {
        thumbnail_path = match media.media_type {
            MediaTypeEnum::Photo => {
                PhotoService::generate_photo_thumbnail(
                    &media.filepath,
                    &media.filename,
                    THUMBNAIL_WIDTH,
                    &user,
                )
                .await
            }
            _ => {
                VideoService::generate_video_thumbnail(
                    &media.filepath,
                    &media.filename,
                    THUMBNAIL_WIDTH,
                    &user,
                )
                .await
            }
        }
        .map_err(|_| AppError::internal())?;
    }

    DownloadService::download_thumbnail(std::path::Path::new(&thumbnail_path)).await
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
