use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

use crate::media::{
    enums::media_type_enum::MediaTypeEnum,
    models::{MediaMetadataModel, MediaModel},
};

#[derive(Serialize)]
pub struct MediaDetailResponseDto {
    pub id: i32,
    pub uuid: Uuid,
    pub user_id: i32,
    pub filename: String,
    pub filepath: String,
    pub media_type: MediaTypeEnum,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub deleted_at: Option<DateTime<Utc>>,
    pub trashed_at: Option<DateTime<Utc>>,
    pub favorited_at: Option<DateTime<Utc>>,
    /// Clockwise degrees the user turned a photo by.
    pub rotation: i16,
    /// Photos: the clip of this Live Photo (stream it to play the motion).
    pub live_video_id: Option<i32>,
    pub created_by: Option<i32>,
    pub updated_by: Option<i32>,
    pub metadata: Option<MediaMetadataModel>,
    /// The caller's albums this media is in, by name.
    pub albums: Vec<AlbumRefDto>,
}

#[derive(Serialize)]
pub struct AlbumRefDto {
    pub id: i32,
    pub name: String,
}

impl From<(MediaModel, Option<MediaMetadataModel>, Vec<AlbumRefDto>)> for MediaDetailResponseDto {
    fn from(
        (media, metadata, albums): (MediaModel, Option<MediaMetadataModel>, Vec<AlbumRefDto>),
    ) -> Self {
        Self {
            id: media.id,
            uuid: media.uuid,
            user_id: media.user_id,
            filename: media.filename,
            filepath: media.filepath,
            media_type: media.media_type,
            created_at: media.created_at,
            updated_at: media.updated_at,
            deleted_at: media.deleted_at,
            trashed_at: media.trashed_at,
            favorited_at: media.favorited_at,
            rotation: media.rotation,
            live_video_id: media.live_video_id,
            created_by: media.created_by,
            updated_by: media.updated_by,
            metadata,
            albums,
        }
    }
}
