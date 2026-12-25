use axum::{extract::State, http::StatusCode, Extension};
use std::sync::Arc;

use crate::album::{
    dtos::{
        AlbumDto, AlbumListResponseDto, AlbumMediaAddedDto, AlbumMediaPayloadDto,
        AlbumMediaRemovedDto, CreateAlbumPayloadDto, UpdateAlbumPayloadDto,
    },
    services::AlbumService,
};
use crate::app::AppState;
use crate::errors::app_error::AppError;
use crate::errors::extract::{Json, Path};
use crate::media::{
    dtos::{
        MediaListPayloadDto, MediaListResponseDto, MediaTimelinePayloadDto,
        MediaTimelineResponseDto,
    },
    services::MediaService,
};
use crate::user::models::UserModel;

pub async fn list_albums(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
) -> Result<Json<AlbumListResponseDto>, AppError> {
    Ok(Json(AlbumListResponseDto {
        data: AlbumService::list(&state.db, user.id).await?,
    }))
}

pub async fn create_album(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Json(payload): Json<CreateAlbumPayloadDto>,
) -> Result<(StatusCode, Json<AlbumDto>), AppError> {
    let album = AlbumService::create(&state.db, user.id, &payload.name).await?;
    Ok((StatusCode::CREATED, Json(album)))
}

pub async fn get_album(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Path(id): Path<i32>,
) -> Result<Json<AlbumDto>, AppError> {
    Ok(Json(AlbumService::get(&state.db, user.id, id).await?))
}

/// Renames the album and/or changes its cover; returns the updated album.
pub async fn update_album(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Path(id): Path<i32>,
    Json(payload): Json<UpdateAlbumPayloadDto>,
) -> Result<Json<AlbumDto>, AppError> {
    if let Some(name) = &payload.name {
        AlbumService::rename(&state.db, user.id, id, name).await?;
    }
    if let Some(cover) = payload.cover_media_id {
        AlbumService::set_cover(&state.db, user.id, id, cover).await?;
    }

    Ok(Json(AlbumService::get(&state.db, user.id, id).await?))
}

/// Deletes the album; its photos and videos stay in the library.
pub async fn delete_album(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Path(id): Path<i32>,
) -> Result<StatusCode, AppError> {
    AlbumService::delete(&state.db, user.id, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The album's items, with the same paging, sorting and filters as /media/list.
pub async fn get_album_media(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Path(id): Path<i32>,
    Json(payload): Json<MediaListPayloadDto>,
) -> Result<Json<MediaListResponseDto>, AppError> {
    AlbumService::get(&state.db, user.id, id).await?;

    Ok(Json(
        MediaService::media_list(&state.db, user.id, payload, Some(id)).await?,
    ))
}

/// The album's months, like /media/timeline.
pub async fn get_album_timeline(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Path(id): Path<i32>,
    Json(payload): Json<MediaTimelinePayloadDto>,
) -> Result<Json<MediaTimelineResponseDto>, AppError> {
    AlbumService::get(&state.db, user.id, id).await?;

    Ok(Json(
        MediaService::media_timeline(&state.db, user.id, payload, Some(id)).await?,
    ))
}

pub async fn add_album_media(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Path(id): Path<i32>,
    Json(payload): Json<AlbumMediaPayloadDto>,
) -> Result<Json<AlbumMediaAddedDto>, AppError> {
    let added = AlbumService::add_media(&state.db, user.id, id, &payload.media_ids).await?;
    Ok(Json(AlbumMediaAddedDto { added }))
}

pub async fn remove_album_media(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<UserModel>,
    Path(id): Path<i32>,
    Json(payload): Json<AlbumMediaPayloadDto>,
) -> Result<Json<AlbumMediaRemovedDto>, AppError> {
    let removed = AlbumService::remove_media(&state.db, user.id, id, &payload.media_ids).await?;
    Ok(Json(AlbumMediaRemovedDto { removed }))
}
