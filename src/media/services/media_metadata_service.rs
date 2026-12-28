use chrono::Utc;

use crate::auth::services::AuthService;
use crate::media::models::{MediaMetadataModel, MediaModel};

pub struct MediaMetadataService {}

impl MediaMetadataService {
    pub async fn create_metadata(
        db: impl sqlx::PgExecutor<'_>,
        media: &MediaModel,
        metadata: &MediaMetadataModel,
    ) -> Result<MediaMetadataModel, sqlx::Error> {
        let actor_id = AuthService::id();
        let now = Utc::now();

        let row = sqlx::query_as!(
            MediaMetadataModel,
            r#"
                insert into media_metadata
                (media_id, original_filename, mime_type, size, width, height, hash, camera_make, camera_model, focal_length, aperture, taken_at, duration, frame_rate, video_codec, audio_codec, video_bitrate, audio_bitrate, sample_rate, latitude, longitude, location_checked_at, created_at, updated_at, created_by, updated_by, content_identifier,
                 taken_at_local, taken_at_source, file_modified_at, dates_checked_at, iso, exposure_time, lens_model, subtypes)
                values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $22, $23, $20, $20, $20, $21, $21, $24,
                        $25, $26, $27, $20, $28, $29, $30, $31)
                returning *
            "#,
            media.id,
            metadata.original_filename,
            metadata.mime_type,
            metadata.size.map(|v| v as i64),
            metadata.width,
            metadata.height,
            metadata.hash,
            metadata.camera_make,
            metadata.camera_model,
            metadata.focal_length,
            metadata.aperture,
            metadata.taken_at,
            metadata.duration,
            metadata.frame_rate,
            metadata.video_codec,
            metadata.audio_codec,
            metadata.video_bitrate,
            metadata.audio_bitrate,
            metadata.sample_rate,
            now,
            actor_id,
            metadata.latitude,
            metadata.longitude,
            metadata.content_identifier,
            metadata.taken_at_local,
            metadata.taken_at_source,
            metadata.file_modified_at,
            metadata.iso,
            metadata.exposure_time,
            metadata.lens_model,
            &metadata.subtypes,
        )
        .fetch_one(db)
        .await?;

        Ok(row)
    }

    pub async fn get_metadata_for_media(
        db: impl sqlx::PgExecutor<'_>,
        media_id: i32,
    ) -> Result<MediaMetadataModel, sqlx::Error> {
        let metadata = sqlx::query_as!(
            MediaMetadataModel,
            r#"select * from media_metadata where deleted_at is null and media_id = $1"#,
            media_id
        )
        .fetch_one(db)
        .await?;

        Ok(metadata)
    }

    /// Marks a video as not checked for browser playback, so the background
    /// converter looks at it again (e.g. after its original was repaired).
    pub async fn reset_playback(
        db: impl sqlx::PgExecutor<'_>,
        media_id: i32,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            r#"update media_metadata set playback = null, updated_at = now()
               where media_id = $1 and deleted_at is null"#,
            media_id
        )
        .execute(db)
        .await?;

        Ok(())
    }
}
