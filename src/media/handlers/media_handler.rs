use axum::{Extension, extract::State, response::Response};
use hyper::{HeaderMap, StatusCode};
use std::sync::Arc;
use tokio::fs;

use crate::album::services::AlbumService;
use crate::app::AppState;
use crate::errors::app_error::AppError;
use crate::errors::extract::{Json, Multipart, Path, Query};
use crate::media::{
    dtos::{
        CheckHashesPayloadDto, CheckHashesResponseDto, DeviceDetailsPayloadDto,
        DeviceDetailsResponseDto, DismissSimilarPayloadDto, EmptyTrashResponseDto,
        MAX_HASHES_PER_REQUEST, MediaDetailResponseDto, MediaDownloadPayloadDto,
        MediaListPayloadDto, MediaListResponseDto, MediaTimelinePayloadDto,
        MediaTimelineResponseDto, OnThisDayPayloadDto, OnThisDayResponseDto, PlacesPayloadDto,
        PlacesResponseDto, RotatePayloadDto, RotateResponseDto, SimilarPayloadDto,
        SimilarResponseDto, TrashListPayloadDto, TrashListResponseDto, UploadResponseDto,
        ZipPayloadDto, ZipPreparedDto,
    },
    enums::media_type_enum::MediaTypeEnum,
    models::{MediaMetadataModel, MediaModel},
    services::{
        DeviceDetailsService, DownloadService, FileService, MediaMetadataService, MediaService,
        PLAYBACK_CONVERTED, PhotoService, SimilarService, ThumbnailService, TrashService,
        UploadService, ZipService,
    },
};
use crate::user::models::UserModel;

/// Loads media owned by `user`, live or in the trash; anything else (missing,
/// permanently deleted, someone else's) is 404.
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
    Multipart(multipart): Multipart,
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

    // Missing, or a large lossless one from before thumbnails were lossy.
    let path = thumbnail_path.clone();
    let (exists, lossless) = tokio::task::spawn_blocking(move || {
        (path.exists(), ThumbnailService::is_lossless_webp(&path))
    })
    .await
    .map_err(|_| AppError::internal())?;

    if !exists || lossless {
        state.check_uploads().await?;
        let metadata = optional_metadata(&state, media.id).await?;
        let made = ThumbnailService::generate(&media, &metadata, thumbnail_path.clone()).await;
        match made {
            Ok(_) => ThumbnailService::remember_size(&state.db, media.id, &thumbnail_path).await,
            // An old thumbnail beats none, e.g. when the original is missing.
            Err(e) if !exists => return Err(e),
            Err(_) => {}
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

    // Unrotated photos browsers can show are served as they are.
    if media.rotation == 0 && PhotoService::is_browser_displayable(&mime_type) {
        return DownloadService::stream_media(media, metadata, headers).await;
    }

    let preview_path =
        FileService::preview_path(&state.upload_dir, &user, &media.filename, media.rotation)?;

    if !fs::try_exists(&preview_path).await? {
        state.check_uploads().await?;
        PhotoService::generate_photo_preview(
            media.id,
            &media.filepath,
            preview_path.clone(),
            expected_dims(&metadata),
            media.rotation,
        )
        .await?;
    }

    DownloadService::serve_file(&preview_path, "image/jpeg").await
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct StreamQuery {
    /// Serve the stored file even when a browser-friendly copy exists.
    #[serde(default)]
    pub original: bool,
}

/// Streams a photo or video. Videos with a browser-friendly copy (see
/// PlaybackService) get that copy unless `?original=true`.
pub async fn stream_media(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Path(id): Path<i32>,
    Query(query): Query<StreamQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let media = owned_media(&state, id, &user).await?;
    let metadata = optional_metadata(&state, media.id).await?;

    let converted = metadata
        .as_ref()
        .is_some_and(|m| m.playback.as_deref() == Some(PLAYBACK_CONVERTED));
    if converted && !query.original {
        let copy = FileService::playback_path(&state.upload_dir, &user, &media.filename)?;
        if fs::try_exists(&copy).await.unwrap_or(false) {
            return DownloadService::stream_file(&copy, "video/mp4", &headers).await;
        }
        // The copy went missing (e.g. a restore from backup without it):
        // make it again, and serve the original meanwhile.
        tracing::warn!("Playback copy of video {id} is missing; converting it again");
        MediaMetadataService::reset_playback(&state.db, media.id).await?;
        state.playback.wake();
    }

    DownloadService::stream_media(media, metadata, headers).await
}

pub async fn get_media_list(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Json(payload): Json<MediaListPayloadDto>,
) -> Result<Json<MediaListResponseDto>, AppError> {
    Ok(Json(
        MediaService::media_list(&state.db, user.id, payload, None).await?,
    ))
}

/// The library's months with counts and list offsets, for jumping to a date.
pub async fn get_media_timeline(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Json(payload): Json<MediaTimelinePayloadDto>,
) -> Result<Json<MediaTimelineResponseDto>, AppError> {
    Ok(Json(
        MediaService::media_timeline(&state.db, user.id, payload, None).await?,
    ))
}

/// Photos and videos taken on this day in earlier years.
pub async fn get_on_this_day(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Json(payload): Json<OnThisDayPayloadDto>,
) -> Result<Json<OnThisDayResponseDto>, AppError> {
    Ok(Json(
        MediaService::on_this_day(&state.db, user.id, payload.date).await?,
    ))
}

/// Every located item, for the map.
pub async fn get_places(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Json(payload): Json<PlacesPayloadDto>,
) -> Result<Json<PlacesResponseDto>, AppError> {
    Ok(Json(
        MediaService::places(&state.db, user.id, payload).await?,
    ))
}

/// Prepares a zip of some items or an album; fetch it with `download_zip`.
pub async fn prepare_zip(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Json(payload): Json<ZipPayloadDto>,
) -> Result<(StatusCode, Json<ZipPreparedDto>), AppError> {
    let (token, filename, count) = ZipService::prepare(
        &state.db,
        user.id,
        payload.media_ids,
        payload.album_id,
        payload.name.as_deref(),
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(ZipPreparedDto {
            token,
            filename,
            count,
        }),
    ))
}

/// Streams a prepared zip.
pub async fn download_zip(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Path(token): Path<String>,
) -> Result<Response, AppError> {
    ZipService::download(&state.db, user.id, &token).await
}

/// Groups of near-identical photos, for keeping one of each.
pub async fn get_similar(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Json(payload): Json<SimilarPayloadDto>,
) -> Result<Json<SimilarResponseDto>, AppError> {
    Ok(Json(
        SimilarService::groups(&state.db, user.id, payload.max_distance).await?,
    ))
}

/// "These aren't the same photo": their pairs aren't suggested again.
pub async fn dismiss_similar(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Json(payload): Json<DismissSimilarPayloadDto>,
) -> Result<StatusCode, AppError> {
    SimilarService::dismiss(&state.db, user.id, &payload.media_ids).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn get_media_detail(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Path(id): Path<i32>,
) -> Result<Json<MediaDetailResponseDto>, AppError> {
    let media = owned_media(&state, id, &user).await?;
    let metadata = optional_metadata(&state, media.id).await?;
    let albums = AlbumService::albums_for_media(&state.db, user.id, media.id).await?;

    Ok(Json((media, metadata, albums).into()))
}

/// Turns a photo (live or trashed); its thumbnail and previews follow,
/// the original is left untouched.
pub async fn rotate_media(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Path(id): Path<i32>,
    Json(payload): Json<RotatePayloadDto>,
) -> Result<Json<RotateResponseDto>, AppError> {
    let media = owned_media(&state, id, &user).await?;
    if media.media_type != MediaTypeEnum::Photo {
        return Err(AppError::BadRequest("Only photos can be rotated".into()));
    }

    state.check_uploads().await?;
    let rotation = MediaService::rotate(&state.db, id, user.id, payload.by)
        .await?
        .ok_or_else(|| AppError::NotFound("Media not found".into()))?;

    // Remake the thumbnail now, so the next request (with the new URL)
    // doesn't wait. Rotated previews are made on first view.
    let media = MediaModel { rotation, ..media };
    let thumbnail_path = FileService::thumbnail_path(&state.upload_dir, &user, &media.filename)?;
    let metadata = optional_metadata(&state, media.id).await?;
    match ThumbnailService::generate(&media, &metadata, thumbnail_path.clone()).await {
        // A quarter turn swaps the tile's shape.
        Ok(_) => ThumbnailService::remember_size(&state.db, id, &thumbnail_path).await,
        Err(e) => tracing::warn!(
            "Couldn't remake the thumbnail of media {id} after rotating: {}",
            e.for_log()
        ),
    }

    Ok(Json(RotateResponseDto { rotation }))
}

/// Marks media (live or in the trash) as a favourite. Idempotent.
pub async fn favorite_media(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Path(id): Path<i32>,
) -> Result<StatusCode, AppError> {
    set_favorite(&state, &user, id, true).await
}

/// Unmarks a favourite. Idempotent.
pub async fn unfavorite_media(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Path(id): Path<i32>,
) -> Result<StatusCode, AppError> {
    set_favorite(&state, &user, id, false).await
}

async fn set_favorite(
    state: &AppState,
    user: &UserModel,
    id: i32,
    favorite: bool,
) -> Result<StatusCode, AppError> {
    if MediaService::set_favorite(&state.db, id, user.id, favorite).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(AppError::NotFound("Media not found".into()))
    }
}

/// Moves media to the trash. Its files are kept until the trash is emptied or
/// the item expires. Trashing an item that is already in the trash is a no-op.
pub async fn delete_media(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Path(id): Path<i32>,
) -> Result<StatusCode, AppError> {
    let media = owned_media(&state, id, &user).await?;

    TrashService::move_to_trash(&state.db, media.id, user.id).await?;

    Ok(StatusCode::NO_CONTENT)
}

/// Takes media out of the trash. Restoring live media is a no-op.
pub async fn restore_media(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Path(id): Path<i32>,
) -> Result<StatusCode, AppError> {
    let media = owned_media(&state, id, &user).await?;

    if TrashService::restore(&state.db, media.id, user.id).await?
        && media.media_type == MediaTypeEnum::Video
    {
        // Trashed videos are skipped by the converter.
        state.playback.wake();
    }

    Ok(StatusCode::NO_CONTENT)
}

/// Deletes trashed media and its files for good. Live media must be moved to
/// the trash first, so nothing is lost by a single mistaken request.
pub async fn delete_media_permanently(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Path(id): Path<i32>,
) -> Result<StatusCode, AppError> {
    let media = owned_media(&state, id, &user).await?;

    if media.trashed_at.is_none() {
        return Err(AppError::Conflict(
            "Move the media to the trash before deleting it permanently".into(),
        ));
    }

    if !TrashService::delete_permanently(&state, &user, media.id).await? {
        // Restored or deleted by a concurrent request.
        return Err(AppError::Conflict("Media is no longer in the trash".into()));
    }

    Ok(StatusCode::NO_CONTENT)
}

pub async fn get_trash_list(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Json(payload): Json<TrashListPayloadDto>,
) -> Result<Json<TrashListResponseDto>, AppError> {
    Ok(Json(
        TrashService::list(&state.db, user.id, payload, state.trash_retention_days).await?,
    ))
}

/// Deletes everything in the trash for good.
pub async fn empty_trash(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
) -> Result<Json<EmptyTrashResponseDto>, AppError> {
    let deleted = TrashService::empty(&state, &user).await?;

    Ok(Json(EmptyTrashResponseDto { deleted }))
}

/// Details from the phone's library for media it backed up: when it was
/// taken, what kind it is, whether it is a favourite.
pub async fn post_device_details(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Json(payload): Json<DeviceDetailsPayloadDto>,
) -> Result<Json<DeviceDetailsResponseDto>, AppError> {
    let (updated, requeued) =
        DeviceDetailsService::apply(&state.db, user.id, &payload.items).await?;
    if requeued {
        state.dates.wake();
    }
    Ok(Json(DeviceDetailsResponseDto { updated }))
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
    let removed = if payload.include_removed {
        Some(MediaService::find_removed_hashes(&state.db, user.id, &payload.hashes).await?)
    } else {
        None
    };

    Ok(Json(CheckHashesResponseDto { existing, removed }))
}
