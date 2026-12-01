use chrono::{DateTime, NaiveDateTime};
use exif::{Reader, Tag};
use image::{
    codecs::jpeg::JpegEncoder, imageops::FilterType, metadata::Orientation, DynamicImage,
    ImageDecoder, ImageReader, ImageResult,
};
use imageinfo::ImageInfo;
use std::{
    fs::{self, File},
    io::{BufWriter, Seek},
    path::PathBuf,
    str::FromStr,
};

use crate::errors::app_error::AppError;
use crate::media::{
    models::MediaMetadataModel,
    services::{LivePhotoService, LocationService, ThumbnailService, VideoService, THUMBNAIL_SIZE},
};

/// Longest edge of a generated preview.
pub const PREVIEW_MAX_DIM: u32 = 2560;
const PREVIEW_JPEG_QUALITY: u8 = 85;

/// True if `w x h` has the same aspect as `exp_w x exp_h`, either way round
/// (rotation swaps them). 3% tolerance absorbs rounding from scaling.
fn aspect_matches(w: u32, h: u32, exp_w: u32, exp_h: u32) -> bool {
    let actual = w as f64 / h as f64;
    let expected = exp_w as f64 / exp_h as f64;
    (actual / expected - 1.0).abs() < 0.03 || (actual * expected - 1.0).abs() < 0.03
}

pub struct PhotoService {}

impl PhotoService {
    pub fn extract_photo_metadata(path: &str, metadata: &mut MediaMetadataModel) {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) => return tracing::warn!("Failed to open {path}: {e}"),
        };

        let mut bufreader = std::io::BufReader::new(file);

        match ImageInfo::from_reader(&mut bufreader) {
            Ok(info) => {
                metadata.width = Some(info.size.width as i32);
                metadata.height = Some(info.size.height as i32);
            }
            Err(e) => {
                tracing::debug!("Photo metadata: {e}");
            }
        }

        match bufreader.rewind() {
            Ok(_) => {}
            Err(e) => {
                tracing::debug!("Photo metadata: {e}");
            }
        }

        match Reader::new().read_from_container(&mut bufreader) {
            Ok(exif) => {
                if let Some((lat, lon)) = LocationService::from_exif(&exif) {
                    metadata.latitude = Some(lat);
                    metadata.longitude = Some(lon);
                }
                for field in exif.fields() {
                    match field.tag {
                        Tag::PixelXDimension => {
                            if let (Ok(width), None) = (
                                i32::from_str(&field.display_value().to_string()),
                                metadata.width,
                            ) {
                                metadata.width = Some(width);
                            }
                        }
                        Tag::PixelYDimension => {
                            if let (Ok(height), None) = (
                                i32::from_str(&field.display_value().to_string()),
                                metadata.height,
                            ) {
                                metadata.height = Some(height);
                            }
                        }
                        Tag::Make => {
                            metadata.camera_make = Some(field.display_value().to_string());
                        }
                        Tag::Model => {
                            metadata.camera_model = Some(field.display_value().to_string());
                        }
                        Tag::FocalLength => {
                            metadata.focal_length =
                                Some(field.display_value().with_unit(&exif).to_string());
                        }
                        Tag::ApertureValue => {
                            metadata.aperture =
                                Some(field.display_value().with_unit(&exif).to_string());
                        }
                        Tag::MakerNote => {
                            if let exif::Value::Undefined(note, _) = &field.value {
                                metadata.content_identifier =
                                    LivePhotoService::content_identifier_from_makernote(note);
                            }
                        }
                        Tag::DateTimeOriginal | Tag::DateTime => {
                            let dt_str = field.display_value().to_string();

                            if let Some(datetime) = Self::parse_exif_datetime(&dt_str) {
                                metadata.taken_at = Some(datetime);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Err(e) => {
                tracing::debug!("Photo metadata: {e}");
            }
        }
    }

    /// Decodes and resizes on a blocking thread; returns the thumbnail path.
    /// Image types every current browser can display, so they need no preview.
    pub fn is_browser_displayable(mime_type: &str) -> bool {
        matches!(
            mime_type,
            "image/jpeg" | "image/png" | "image/gif" | "image/webp" | "image/avif" | "image/bmp"
        )
    }

    /// Stored pixel dimensions from metadata, used to sanity-check ffmpeg output.
    pub fn expected_dims(width: Option<i32>, height: Option<i32>) -> Option<(u32, u32)> {
        match (width, height) {
            (Some(w), Some(h)) if w > 0 && h > 0 => Some((w as u32, h as u32)),
            _ => None,
        }
    }

    /// Writes an upright WebP thumbnail (see ThumbnailService).
    /// `img` turned clockwise by `rotation` degrees (0, 90, 180 or 270).
    pub fn rotate(img: DynamicImage, rotation: i16) -> DynamicImage {
        match rotation {
            90 => img.rotate90(),
            180 => img.rotate180(),
            270 => img.rotate270(),
            _ => img,
        }
    }

    pub async fn generate_photo_thumbnail(
        filepath: &str,
        thumbnail_path: PathBuf,
        expected: Option<(u32, u32)>,
        rotation: i16,
    ) -> Result<PathBuf, AppError> {
        let img = Self::rotate(
            Self::load_upright(filepath, THUMBNAIL_SIZE, expected).await?,
            rotation,
        );

        tokio::task::spawn_blocking(move || {
            ThumbnailService::write(&thumbnail_path, &img).map_err(ThumbnailService::failed)
        })
        .await
        .map_err(|_| AppError::internal())?
    }

    /// Writes a browser-viewable JPEG (long edge at most PREVIEW_MAX_DIM) for
    /// formats browsers can't show, such as HEIC.
    pub async fn generate_photo_preview(
        filepath: &str,
        preview_path: PathBuf,
        expected: Option<(u32, u32)>,
        rotation: i16,
    ) -> Result<PathBuf, AppError> {
        let img = Self::rotate(
            Self::load_upright(filepath, PREVIEW_MAX_DIM, expected).await?,
            rotation,
        );

        tokio::task::spawn_blocking(move || -> Result<PathBuf, AppError> {
            if let Some(parent) = preview_path.parent() {
                fs::create_dir_all(parent)?;
            }

            let img = if img.width() > PREVIEW_MAX_DIM || img.height() > PREVIEW_MAX_DIM {
                img.resize(PREVIEW_MAX_DIM, PREVIEW_MAX_DIM, FilterType::Lanczos3)
            } else {
                img
            };

            // Write then rename, so a concurrent request never serves a partial file.
            let partial = preview_path.with_extension("jpg.part");
            let file = BufWriter::new(File::create(&partial)?);
            JpegEncoder::new_with_quality(file, PREVIEW_JPEG_QUALITY)
                .encode_image(&img.to_rgb8())
                .map_err(|e| {
                    tracing::warn!("Failed to encode preview: {e}");
                    AppError::InternalServerError("Failed to generate preview".into())
                })?;
            fs::rename(&partial, &preview_path)?;

            Ok(preview_path)
        })
        .await
        .map_err(|_| AppError::internal())?
    }

    /// Decodes an image upright. Uses the `image` crate (applying EXIF
    /// orientation) and falls back to ffmpeg for formats it can't read, such as
    /// HEIC. The ffmpeg result is shrunk to fit `max_dim` and rejected if its aspect
    /// ratio doesn't match the stored dimensions: an old ffmpeg decodes only
    /// one tile of a tiled HEIC, which would make a wrong-but-plausible image.
    async fn load_upright(
        filepath: &str,
        max_dim: u32,
        expected: Option<(u32, u32)>,
    ) -> Result<DynamicImage, AppError> {
        let path = filepath.to_string();
        let native = tokio::task::spawn_blocking(move || Self::decode_native(&path))
            .await
            .map_err(|_| AppError::internal())?;

        let error = match native {
            Ok(img) => return Ok(img),
            Err(e) => e,
        };
        tracing::debug!("image crate can't decode {filepath} ({error}); trying ffmpeg");

        let ppm = VideoService::decode_still_ppm(filepath).await?;
        let img = tokio::task::spawn_blocking(move || {
            image::load_from_memory_with_format(&ppm, image::ImageFormat::Pnm).map(|img| {
                // Shrink once here so callers work on a bounded image.
                if img.width() > max_dim || img.height() > max_dim {
                    img.resize(max_dim, max_dim, FilterType::Triangle)
                } else {
                    img
                }
            })
        })
        .await
        .map_err(|_| AppError::internal())?
        .map_err(|e| {
            tracing::warn!("Unreadable ffmpeg output for {filepath}: {e}");
            AppError::InternalServerError("Failed to decode image".into())
        })?;

        if let Some((w, h)) = expected {
            if !aspect_matches(img.width(), img.height(), w, h) {
                tracing::warn!(
                    "ffmpeg decoded {filepath} as {}x{}, expected the aspect of {w}x{h}; \
                     tiled HEIC needs ffmpeg 7.1 or newer",
                    img.width(),
                    img.height()
                );
                return Err(AppError::InternalServerError(
                    "Failed to decode image".into(),
                ));
            }
        }

        Ok(img)
    }

    fn decode_native(path: &str) -> ImageResult<DynamicImage> {
        let mut decoder = ImageReader::open(path)?
            .with_guessed_format()?
            .into_decoder()?;
        let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
        let mut img = DynamicImage::from_decoder(decoder)?;
        img.apply_orientation(orientation);
        Ok(img)
    }

    fn parse_exif_datetime(dt_str: &str) -> Option<NaiveDateTime> {
        let formats = [
            "%Y:%m:%d %H:%M:%S",
            "%Y:%m:%d %H:%M:%S%:z",
            "%Y-%m-%d %H:%M:%S",
            "%Y-%m-%d %H:%M:%S%:z",
            "%+",
        ];

        for format in &formats {
            if let Ok(datetime) = DateTime::parse_from_str(dt_str, format) {
                return Some(datetime.naive_local());
            } else if let Ok(naive) = NaiveDateTime::parse_from_str(dt_str, format) {
                return Some(naive);
            }
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aspect_check_accepts_scaled_and_rotated_rejects_tiles() {
        assert!(aspect_matches(400, 300, 4032, 3024));
        assert!(aspect_matches(300, 400, 4032, 3024), "rotated");
        assert!(!aspect_matches(400, 400, 4032, 3024), "single 512x512 tile");
    }

    #[test]
    fn browser_displayable_types() {
        assert!(PhotoService::is_browser_displayable("image/jpeg"));
        assert!(!PhotoService::is_browser_displayable("image/heif"));
        assert!(!PhotoService::is_browser_displayable("image/tiff"));
    }
}
