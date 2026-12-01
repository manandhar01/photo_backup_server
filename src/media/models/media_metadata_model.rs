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
    /// The moment it was taken; sorts the library.
    pub taken_at: Option<DateTime<Utc>>,
    /// The clock time where it was taken; shown, and groups days and months.
    pub taken_at_local: Option<NaiveDateTime>,
    /// Where the date came from: `exif`, `exif_local`, `video`, `phone`,
    /// `filename` or `browser`. `None` means no date was found and the
    /// upload time stands in.
    pub taken_at_source: Option<String>,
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
    /// When the phone's library says it was taken, as the phone reported it.
    #[serde(skip_serializing)]
    pub phone_taken_at: Option<DateTime<Utc>>,
    /// The file's last-modified time, as the browser reported it.
    #[serde(skip_serializing)]
    pub file_modified_at: Option<DateTime<Utc>>,
    /// When the date was last worked out; `None` queues it for the date worker.
    #[serde(skip_serializing)]
    #[allow(dead_code)] // only written by queries; here so `select *` maps
    pub dates_checked_at: Option<DateTime<Utc>>,
    pub iso: Option<i32>,
    /// e.g. "1/120 s".
    pub exposure_time: Option<String>,
    pub lens_model: Option<String>,
    /// What kind of photo or video it is, e.g. `screenshot`, `panorama`,
    /// `slow_mo`; from the phone, or guessed from the file.
    pub subtypes: Vec<String>,
    /// The thumbnail's size: the item's shape as shown (upright, with the
    /// user's rotation). `None` until the thumbnail has been made.
    pub thumb_width: Option<i32>,
    pub thumb_height: Option<i32>,
    /// When the phone first sent its details.
    #[serde(skip_serializing)]
    #[allow(dead_code)] // only written by queries; here so `select *` maps
    pub phone_details_at: Option<DateTime<Utc>>,

    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub deleted_at: Option<DateTime<Utc>>,
    pub created_by: Option<i32>,
    pub updated_by: Option<i32>,
}
