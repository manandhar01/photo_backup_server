use ffprobe::FfProbe;
use mainstay::cause;
use std::{
    io,
    path::{Path, PathBuf},
};
use tokio::process::Command;

use crate::errors::app_error::AppError;
use crate::media::{
    models::MediaMetadataModel,
    services::{
        FileDates, LivePhotoService, LocationService, QUICKTIME_CONTENT_IDENTIFIER,
        ThumbnailService,
    },
};
use crate::utility::program;

/// iPhones write the local time with its zone here, e.g. "2024-01-02T05:00:00+0545".
const QUICKTIME_CREATION_DATE: &str = "com.apple.quicktime.creationdate";

pub struct VideoService {}

impl VideoService {
    /// What ffprobe says about a file; `None` if it can't be read. An error if ffprobe was cut
    /// off by the server stopping: that says nothing about the file, so try again later.
    pub async fn probe(path: &Path) -> io::Result<Option<FfProbe>> {
        let mut command = Command::new("ffprobe");
        command
            .args(["-v", "quiet", "-show_format", "-show_streams"])
            .args(["-print_format", "json"])
            .arg(path);
        let reason = match program::output(&mut command).await {
            Ok(output) if program::was_told_to_end(output.status) => {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "ffprobe was stopped",
                ));
            }
            Ok(output) if output.status.success() => match serde_json::from_slice(&output.stdout) {
                Ok(probe) => return Ok(Some(probe)),
                Err(e) => cause::of(&e.into()),
            },
            Ok(output) => output.status.to_string(),
            Err(e) => cause::of(&e.into()),
        };
        tracing::warn!("Could not analyze file with ffprobe: {reason}");
        Ok(None)
    }

    /// Fills in what the file says about itself and returns its date clues.
    pub fn extract_video_metadata(info: FfProbe, metadata: &mut MediaMetadataModel) -> FileDates {
        let mut dates = FileDates::default();
        if let Some(duration_str) = &info.format.duration
            && let Ok(duration) = duration_str.parse::<f64>()
        {
            metadata.duration = Some(duration);
        }

        if let Some(tags) = &info.format.tags {
            if let Some(id) = tags
                .extra
                .get(QUICKTIME_CONTENT_IDENTIFIER)
                .and_then(|v| v.as_str())
                .and_then(LivePhotoService::clean)
            {
                metadata.content_identifier = Some(id);
            }
            if let Some((lat, lon)) = LocationService::from_video_tags(&tags.extra) {
                metadata.latitude = Some(lat);
                metadata.longitude = Some(lon);
            }
            dates.video_local = tags
                .extra
                .get(QUICKTIME_CREATION_DATE)
                .and_then(|v| v.as_str())
                .and_then(parse_local_date);
            dates.video_utc = tags
                .creation_time
                .as_deref()
                .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                .map(|t| t.to_utc());
        }

        for stream in info.streams {
            match stream.codec_type.as_deref() {
                Some("video") => {
                    metadata.video_codec = stream.codec_name.clone();
                    metadata.width = stream.width.map(|w| w as i32);
                    metadata.height = stream.height.map(|h| h as i32);
                    metadata.video_bitrate = stream.bit_rate.clone();
                    metadata.frame_rate = Self::parse_ffmpeg_rational(&stream.avg_frame_rate);
                }
                Some("audio") => {
                    metadata.audio_codec = stream.codec_name.clone();
                    metadata.audio_bitrate = stream.bit_rate.clone();
                    metadata.sample_rate = stream.sample_rate.clone();
                }
                _ => {}
            }
        }
        dates
    }

    /// WebP thumbnail for a video: an animated preview when ffmpeg can encode WebP,
    /// otherwise a still frame encoded by the `image` crate. Returns the thumbnail path.
    pub async fn generate_video_thumbnail(
        media_id: i32,
        filepath: &str,
        thumbnail_path: PathBuf,
        max_width: u32,
    ) -> Result<PathBuf, AppError> {
        if let Some(parent) = thumbnail_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        match Self::animated_preview(filepath, &thumbnail_path, max_width).await {
            Ok(()) => return Ok(thumbnail_path),
            Err(reason) => {
                // Common cause: an ffmpeg build without libwebp. Fall back to a still frame.
                tracing::info!(
                    "Animated WebP preview of media {media_id} unavailable ({reason}); using a \
                     still frame"
                );
            }
        }

        let frame = Self::extract_frame_png(media_id, filepath, max_width).await?;

        tokio::task::spawn_blocking(move || {
            let failed = |why: String| ThumbnailService::failed(media_id, &why);
            let img = image::load_from_memory(&frame)
                .map_err(|e| failed(ThumbnailService::image_problem(e)))?;
            ThumbnailService::write(&thumbnail_path, &img).map_err(|e| failed(cause::of(&e.into())))
        })
        .await
        .map_err(|_| AppError::internal())?
    }

    /// Short animated WebP preview, encoded by ffmpeg (needs ffmpeg built with libwebp). Made
    /// under another name first: ffmpeg can be cut off, and half a preview would stay. The error
    /// is for the log, so it leaves out what ffmpeg says: that can quote the file's name.
    async fn animated_preview(
        filepath: &str,
        thumbnail_path: &Path,
        max_width: u32,
    ) -> Result<(), String> {
        let partial = Partial(
            thumbnail_path.with_extension(format!("{}.part", uuid::Uuid::new_v4().simple())),
        );
        let output = program::output(
            Command::new("ffmpeg")
                .args(["-y", "-hide_banner", "-loglevel", "error"])
                .args(["-ss", "00:00:01", "-t", "3", "-i"])
                .arg(filepath)
                .args([
                    "-vf",
                    &format!("fps=10,scale={max_width}:-1:flags=lanczos"),
                    "-loop",
                    "0",
                    "-f",
                    "webp",
                ])
                .arg(&partial.0),
        )
        .await
        .map_err(|e| format!("could not run ffmpeg: {}", cause::of(&e.into())))?;

        let produced = tokio::fs::metadata(&partial.0)
            .await
            .map(|m| m.len() > 0)
            .unwrap_or(false);

        if output.status.success() && produced {
            tokio::fs::rename(&partial.0, thumbnail_path)
                .await
                .map_err(|e| cause::of(&e.into()))
        } else {
            Err(format!("ffmpeg: {}", output.status))
        }
    }

    /// One frame as PNG on stdout; tries 1s in, then the first frame for very short clips.
    async fn extract_frame_png(
        media_id: i32,
        filepath: &str,
        max_width: u32,
    ) -> Result<Vec<u8>, AppError> {
        let mut ended = String::new();

        for seek in ["00:00:01", "00:00:00"] {
            let output = program::output(
                Command::new("ffmpeg")
                    .args(["-hide_banner", "-loglevel", "error", "-ss", seek, "-i"])
                    .arg(filepath)
                    .args([
                        "-frames:v",
                        "1",
                        "-vf",
                        &format!("scale={max_width}:-1:flags=lanczos"),
                        "-f",
                        "image2pipe",
                        "-c:v",
                        "png",
                        "-",
                    ]),
            )
            .await
            .map_err(|e| {
                tracing::warn!("Failed to run ffmpeg: {}", cause::of(&e.into()));
                AppError::InternalServerError("Failed to generate thumbnail")
            })?;

            if output.status.success() && !output.stdout.is_empty() {
                return Ok(output.stdout);
            }

            ended = output.status.to_string();
        }

        tracing::warn!("ffmpeg could not extract a frame from media {media_id}: {ended}");
        Err(AppError::InternalServerError(
            "Failed to generate thumbnail",
        ))
    }

    /// Decodes a still image the `image` crate can't read (e.g. HEIC) to a
    /// full-size, upright PPM; callers resize. Tiled HEIC (what iPhones produce)
    /// needs ffmpeg 8.1 or newer, which assembles the tiles with an internal
    /// filter graph, so no -vf scaling can be added here. Older versions return
    /// a single tile, which callers detect by aspect ratio.
    pub async fn decode_still_ppm(media_id: i32, filepath: &str) -> Result<Vec<u8>, AppError> {
        let output = program::output(
            Command::new("ffmpeg")
                .args(["-hide_banner", "-loglevel", "error", "-i"])
                .arg(filepath)
                .args([
                    "-frames:v",
                    "1",
                    "-f",
                    "image2pipe",
                    "-c:v",
                    "ppm",
                    "-pix_fmt",
                    "rgb24",
                    "-",
                ]),
        )
        .await
        .map_err(|e| {
            tracing::warn!("Failed to run ffmpeg: {}", cause::of(&e.into()));
            AppError::InternalServerError("Failed to decode image")
        })?;

        if output.status.success() && !output.stdout.is_empty() {
            return Ok(output.stdout);
        }

        tracing::warn!(
            "ffmpeg could not decode media {media_id}: {}",
            output.status
        );
        Err(AppError::InternalServerError("Failed to decode image"))
    }

    fn parse_ffmpeg_rational(rate: &str) -> Option<f32> {
        let parts: Vec<&str> = rate.split('/').collect();

        if parts.len() == 2
            && let (Ok(n), Ok(d)) = (parts[0].parse::<f32>(), parts[1].parse::<f32>())
            && d != 0.0
        {
            return Some(n / d);
        }
        None
    }
}

/// A file that is removed unless it is renamed first.
struct Partial(PathBuf);

impl Drop for Partial {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A local time with its zone, as iPhones write it ("2024-01-02T05:00:00+0545")
/// or in RFC 3339 form.
fn parse_local_date(text: &str) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    chrono::DateTime::parse_from_str(text.trim(), "%Y-%m-%dT%H:%M:%S%z")
        .or_else(|_| chrono::DateTime::parse_from_rfc3339(text.trim()))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apple_creation_dates() {
        let want = chrono::DateTime::parse_from_rfc3339("2024-01-02T05:00:00+05:45").ok();
        assert_eq!(parse_local_date("2024-01-02T05:00:00+0545"), want);
        assert_eq!(parse_local_date("2024-01-02T05:00:00+05:45"), want);
        assert_eq!(parse_local_date("yesterday"), None);
    }
}
