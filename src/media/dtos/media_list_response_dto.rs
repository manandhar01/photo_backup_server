use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

use crate::media::{dtos::PaginationMetadataDto, enums::media_type_enum::MediaTypeEnum};

#[derive(Serialize)]
pub struct MediaListResponseDto {
    pub data: Vec<MediaListRow>,
    pub pagination: PaginationMetadataDto,
}

/// The trash, most recently trashed first.
#[derive(Serialize)]
pub struct TrashListResponseDto {
    pub data: Vec<MediaListRow>,
    pub pagination: PaginationMetadataDto,
    /// Items are deleted for good this many days after `trashed_at`.
    pub retention_days: u32,
}

#[derive(Serialize)]
pub struct EmptyTrashResponseDto {
    /// How many items were permanently deleted.
    pub deleted: usize,
}

#[derive(Serialize)]
pub struct MediaListRow {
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
    #[serde(skip_serializing)]
    #[allow(dead_code)] // listed clips are never linked; here so `a.*` maps
    pub live_photo_id: Option<i32>,
    pub created_by: Option<i32>,
    pub updated_by: Option<i32>,

    pub media_metadata: Option<serde_json::Value>,
}
