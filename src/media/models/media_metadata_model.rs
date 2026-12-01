use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use uuid::Uuid;

#[derive(Debug, Default, Serialize, Deserialize, FromRow)]
pub struct MediaMetadataModel {
    pub id: i32,
    pub uuid: Uuid,

    pub media_id: i32,
    pub original_filename: Option<String>,
    pub mime_type: Option<String>,
    pub size: Option<i64>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub hash: Option<String>,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub focal_length: Option<String>,
    pub aperture: Option<String>,
    pub taken_at: Option<NaiveDateTime>,
    pub duration: Option<f64>,
    pub frame_rate: Option<f32>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub video_bitrate: Option<String>,
    pub audio_bitrate: Option<String>,
    pub sample_rate: Option<String>,
    /// Decimal degrees (WGS 84), from EXIF GPS or a video's location tag.
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    /// When the file was read for a location; `None` until the backfill
    /// reaches media uploaded before locations were read.
    #[serde(skip_serializing)]
    #[allow(dead_code)] // only written by queries; here so `select *` maps
    pub location_checked_at: Option<DateTime<Utc>>,
    /// Difference hash of the upright thumbnail, for finding similar photos.
    #[serde(skip_serializing)]
    #[allow(dead_code)] // read by SimilarService's own queries
    pub dhash: Option<i64>,
    #[serde(skip_serializing)]
    #[allow(dead_code)] // only written by queries; here so `select *` maps
    pub dhash_checked_at: Option<DateTime<Utc>>,
    /// Videos only: how it plays in browsers. `None` while not checked yet,
    /// `original` (plays as stored), `converted` (a browser-friendly copy is
    /// streamed) or `failed` (the original is streamed).
    pub playback: Option<String>,
    /// Apple's Live Photo content identifier, shared by a still and its clip.
    #[serde(skip_serializing)]
    pub content_identifier: Option<String>,

    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub deleted_at: Option<DateTime<Utc>>,
    pub created_by: Option<i32>,
    pub updated_by: Option<i32>,
}
