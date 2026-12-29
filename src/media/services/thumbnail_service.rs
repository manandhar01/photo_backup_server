use image::{DynamicImage, ImageError, imageops::FilterType};
use mainstay::cause;
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use crate::errors::app_error::AppError;
use crate::media::{
    enums::media_type_enum::MediaTypeEnum,
    models::{MediaMetadataModel, MediaModel},
    services::{FileService, MediaMetadataService, PhotoService, VideoService},
};
use crate::storage::services::{Folder, FolderService};
use crate::user::models::UserModel;

/// Longest edge of a thumbnail.
pub const THUMBNAIL_SIZE: u32 = 400;

/// WebP quality (0-100). At 400px, 80 looks the same as lossless and is
/// about a tenth of the size (12-26 KB instead of 130-170 KB for photos).
const THUMBNAIL_QUALITY: f32 = 80.0;

pub struct ThumbnailService {}

impl ThumbnailService {
    /// Shrinks `img` to fit within THUMBNAIL_SIZE (never enlarging it) and
    /// encodes it as lossy WebP, keeping transparency if it has any.
    pub fn encode(img: &DynamicImage) -> Vec<u8> {
        let fitted;
        let img = if img.width() > THUMBNAIL_SIZE || img.height() > THUMBNAIL_SIZE {
            fitted = img.resize(THUMBNAIL_SIZE, THUMBNAIL_SIZE, FilterType::Lanczos3);
            &fitted
        } else {
            img
        };

        let (w, h) = (img.width(), img.height());
        let encoded = if img.color().has_alpha() {
            let rgba = img.to_rgba8();
            webp::Encoder::from_rgba(&rgba, w, h).encode(THUMBNAIL_QUALITY)
        } else {
            let rgb = img.to_rgb8();
            webp::Encoder::from_rgb(&rgb, w, h).encode(THUMBNAIL_QUALITY)
        };

        encoded.to_vec()
    }

    /// Writes a thumbnail through a `.part` file, so a concurrent request
    /// never serves half of one. Blocking.
    pub fn write(path: &Path, img: &DynamicImage) -> io::Result<PathBuf> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let partial = path.with_extension("webp.part");
        fs::write(&partial, Self::encode(img))?;
        fs::rename(&partial, path)?;

        Ok(path.to_path_buf())
    }

    /// Whether the file is a lossless (VP8L) WebP: how thumbnails were made
    /// before lossy encoding. Animated (VP8X) and lossy (VP8) ones are not.
    pub fn is_lossless_webp(path: &Path) -> bool {
        let mut header = [0u8; 16];
        match fs::File::open(path).and_then(|mut f| f.read_exact(&mut header)) {
            Ok(()) => &header[0..4] == b"RIFF" && &header[8..16] == b"WEBPVP8L",
            Err(_) => false,
        }
    }

    /// (Re)generates the thumbnail for a photo or video from its original.
    pub async fn generate(
        media: &MediaModel,
        metadata: &Option<MediaMetadataModel>,
        thumbnail_path: PathBuf,
    ) -> Result<PathBuf, AppError> {
        match media.media_type {
            MediaTypeEnum::Photo => {
                let expected = metadata
                    .as_ref()
                    .and_then(|m| PhotoService::expected_dims(m.width, m.height));
                PhotoService::generate_photo_thumbnail(
                    media.id,
                    &media.filepath,
                    thumbnail_path,
                    expected,
                    media.rotation,
                )
                .await
            }
            MediaTypeEnum::Video => {
                VideoService::generate_video_thumbnail(
                    media.id,
                    &media.filepath,
                    thumbnail_path,
                    THUMBNAIL_SIZE,
                )
                .await
            }
            MediaTypeEnum::Unknown => Err(AppError::NotFound("Thumbnail not found".into())),
        }
    }

    /// The pixel size of a thumbnail file, from its header. Blocking.
    pub fn read_size(path: &Path) -> Option<(i32, i32)> {
        let info = imageinfo::ImageInfo::from_file_path(path).ok()?;
        let (w, h) = (info.size.width as i32, info.size.height as i32);
        (w > 0 && h > 0).then_some((w, h))
    }

    /// Stores the size of `media_id`'s thumbnail at `path`, just written.
    /// Best effort: the web falls back to square tiles without it.
    pub async fn remember_size(pool: &sqlx::PgPool, media_id: i32, path: &Path) {
        let path = path.to_path_buf();
        let Ok(Some((w, h))) = tokio::task::spawn_blocking(move || Self::read_size(&path)).await
        else {
            return;
        };
        if let Err(e) = sqlx::query!(
            r#"update media_metadata set thumb_width = $2, thumb_height = $3
               where media_id = $1 and deleted_at is null"#,
            media_id,
            w,
            h
        )
        .execute(pool)
        .await
        {
            tracing::warn!(
                "Couldn't store the thumbnail size of media {media_id}: {}",
                cause::of_database(&e)
            );
        }
    }

    /// Reads the size of thumbnails made before sizes were stored. Missing
    /// thumbnails are skipped: they get one (and a size) on first request.
    /// Returns how many were filled in.
    pub async fn backfill_sizes(pool: &sqlx::PgPool, upload_dir: &Path) -> Result<usize, AppError> {
        let users = sqlx::query_as!(UserModel, r#"select * from sys_users"#)
            .fetch_all(pool)
            .await?;
        let pending = sqlx::query!(
            r#"select a.id, a.user_id, a.filename
               from media a
               join media_metadata b on a.id = b.media_id and b.deleted_at is null
               where a.deleted_at is null and b.thumb_width is null
                 and a.media_type in ($1, $2)
               order by a.id"#,
            MediaTypeEnum::Photo as i32,
            MediaTypeEnum::Video as i32
        )
        .fetch_all(pool)
        .await?;

        if pending.is_empty() {
            return Ok(0);
        }
        FolderService::check(pool, Folder::Uploads, upload_dir).await?;
        let mut filled = 0;
        for row in pending {
            let Some(user) = users.iter().find(|u| u.id == row.user_id) else {
                continue;
            };
            let Ok(path) = FileService::thumbnail_path(upload_dir, user, &row.filename) else {
                continue;
            };
            let size = tokio::task::spawn_blocking(move || Self::read_size(&path))
                .await
                .ok()
                .flatten();
            if let Some((w, h)) = size {
                sqlx::query!(
                    r#"update media_metadata set thumb_width = $2, thumb_height = $3
                       where media_id = $1 and deleted_at is null"#,
                    row.id,
                    w,
                    h
                )
                .execute(pool)
                .await?;
                filled += 1;
            }
        }
        Ok(filled)
    }

    /// Converts thumbnails made before they were lossy, one at a time. Already-converted ones
    /// are skipped, so it is cheap to run on every start. The thumbnail endpoint also converts
    /// on request, so nothing waits for this.
    ///
    /// Returns how many thumbnails were converted.
    pub async fn upgrade_lossless(
        pool: &sqlx::PgPool,
        upload_dir: &Path,
    ) -> Result<usize, AppError> {
        let users = sqlx::query_as!(UserModel, r#"select * from sys_users"#)
            .fetch_all(pool)
            .await?;
        let media = sqlx::query_as!(
            MediaModel,
            r#"select * from media where deleted_at is null and media_type in ($1, $2)
               order by id"#,
            MediaTypeEnum::Photo as i32,
            MediaTypeEnum::Video as i32
        )
        .fetch_all(pool)
        .await?;

        if media.is_empty() {
            return Ok(0);
        }
        let disk = FolderService::check(pool, Folder::Uploads, upload_dir).await?;
        let mut converted = 0;
        for item in &media {
            let Some(user) = users.iter().find(|u| u.id == item.user_id) else {
                continue;
            };
            let Ok(path) = FileService::thumbnail_path(upload_dir, user, &item.filename) else {
                continue;
            };

            let check = path.clone();
            let lossless = tokio::task::spawn_blocking(move || Self::is_lossless_webp(&check))
                .await
                .unwrap_or(false);
            if !lossless {
                continue; // already lossy, animated, or missing (made on request)
            }

            let metadata = MediaMetadataService::get_metadata_for_media(pool, item.id)
                .await
                .ok();
            disk.check().await?;
            match Self::generate(item, &metadata, path.clone()).await {
                Ok(_) => {
                    Self::remember_size(pool, item.id, &path).await;
                    converted += 1;
                }
                // e.g. the original is missing: keep the old thumbnail.
                Err(e) => tracing::debug!(
                    "Could not convert thumbnail of media {}: {}",
                    item.id,
                    e.for_log()
                ),
            }
        }

        Ok(converted)
    }

    /// Logs why a thumbnail couldn't be made, and gives the API error for it. `why` must be fit
    /// for the log.
    pub fn failed(media_id: i32, why: &str) -> AppError {
        tracing::warn!("Failed to generate the thumbnail of media {media_id}: {why}");
        AppError::InternalServerError("Failed to generate thumbnail")
    }

    /// An image error for the log. Its own text can quote what is in the file.
    pub fn image_problem(e: ImageError) -> String {
        match e {
            ImageError::IoError(e) => cause::of(&e.into()),
            ImageError::Decoding(_) => "damaged, or not an image".into(),
            ImageError::Encoding(_) => "it can't be encoded".into(),
            ImageError::Parameter(_) => "wrong parameters".into(),
            ImageError::Limits(_) => "too large".into(),
            ImageError::Unsupported(_) => "a format that isn't supported".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{GenericImageView, ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};

    /// A busy photo-like test pattern, so lossless encoding is expensive.
    fn noisy(w: u32, h: u32) -> DynamicImage {
        DynamicImage::ImageRgb8(RgbImage::from_fn(w, h, |x, y| {
            let n = (x.wrapping_mul(7919) ^ y.wrapping_mul(104_729)) % 61;
            Rgb([(x % 256) as u8, (y % 256) as u8, (n * 4) as u8])
        }))
    }

    #[test]
    fn encodes_a_small_lossy_webp_that_fits_the_box() {
        let img = noisy(1600, 900);
        let data = ThumbnailService::encode(&img);

        assert_eq!(&data[0..4], b"RIFF");
        assert_eq!(&data[8..16], b"WEBPVP8 ", "lossy, not VP8L");

        let decoded = image::load_from_memory_with_format(&data, ImageFormat::WebP).unwrap();
        assert_eq!(decoded.dimensions(), (400, 225));

        let mut lossless = std::io::Cursor::new(Vec::new());
        img.resize(400, 400, FilterType::Lanczos3)
            .write_to(&mut lossless, ImageFormat::WebP)
            .unwrap();
        assert!(
            data.len() * 3 < lossless.get_ref().len(),
            "lossy {} vs lossless {}",
            data.len(),
            lossless.get_ref().len()
        );
    }

    #[test]
    fn small_images_are_not_enlarged() {
        let data = ThumbnailService::encode(&noisy(120, 80));
        let decoded = image::load_from_memory(&data).unwrap();
        assert_eq!(decoded.dimensions(), (120, 80));
    }

    #[test]
    fn transparency_is_kept() {
        let img = DynamicImage::ImageRgba8(RgbaImage::from_fn(50, 50, |x, _| {
            Rgba([200, 100, 50, if x < 25 { 0 } else { 255 }])
        }));
        let decoded = image::load_from_memory(&ThumbnailService::encode(&img)).unwrap();
        assert!(decoded.color().has_alpha());
        assert_eq!(decoded.get_pixel(5, 25)[3], 0);
        assert_eq!(decoded.get_pixel(45, 25)[3], 255);
    }

    #[test]
    fn tells_old_lossless_thumbnails_apart() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.webp");
        noisy(64, 64)
            .save_with_format(&old, ImageFormat::WebP)
            .unwrap();
        assert!(ThumbnailService::is_lossless_webp(&old));

        let new = dir.path().join("new.webp");
        ThumbnailService::write(&new, &noisy(64, 64)).unwrap();
        assert!(!ThumbnailService::is_lossless_webp(&new));
        assert!(!dir.path().join("new.webp.part").exists());

        assert!(!ThumbnailService::is_lossless_webp(
            &dir.path().join("missing.webp")
        ));
    }
}
