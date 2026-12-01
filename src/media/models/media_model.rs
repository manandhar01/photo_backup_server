use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use uuid::Uuid;

use crate::media::enums::media_type_enum::MediaTypeEnum;

#[derive(Debug, Serialize, Deserialize, FromRow)]
pub struct MediaModel {
    pub id: i32,
    pub uuid: Uuid,

    pub user_id: i32,
    pub filename: String,
    pub filepath: String,
    pub media_type: MediaTypeEnum,

    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub deleted_at: Option<DateTime<Utc>>,
    /// Set while the media is in the trash (still restorable).
    pub trashed_at: Option<DateTime<Utc>>,
    /// Set while the media is a favourite.
    pub favorited_at: Option<DateTime<Utc>>,
    /// Clockwise degrees (0, 90, 180, 270) the user turned a photo by.
    pub rotation: i16,
    /// Photos: the clip of this Live Photo, once both halves are in.
    pub live_video_id: Option<i32>,
    /// Clips: the Live Photo they belong to; such clips are hidden from the library.
    pub live_photo_id: Option<i32>,
    pub created_by: Option<i32>,
    pub updated_by: Option<i32>,
}
