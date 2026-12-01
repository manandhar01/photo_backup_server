use ffprobe::ffprobe;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::process::Command;

use crate::errors::app_error::AppError;
use crate::media::{
    models::MediaMetadataModel,
    services::{LivePhotoService, LocationService, ThumbnailService, QUICKTIME_CONTENT_IDENTIFIER},
};

pub struct VideoService {}

impl VideoService {
    pub fn extract_video_metadata(path: &str, metadata: &mut MediaMetadataModel) {
        match ffprobe(path) {
            Ok(info) => {
                if let Some(duration_str) = &info.format.duration {
                    if let Ok(duration) = duration_str.parse::<f64>() {
                        metadata.duration = Some(duration);
                    }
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
                    if let Some(creation_time) = &tags.creation_time {
                        if let Ok(datetime) = chrono::DateTime::parse_from_rfc3339(creation_time) {
                            metadata.taken_at = Some(datetime.naive_utc());
                        }
                    }
                }

                for stream in info.streams {
                    match stream.codec_type.as_deref() {
                        Some("video") => {
                            metadata.video_codec = stream.codec_name.clone();
                            metadata.width = stream.width.map(|w| w as i32);
                            metadata.height = stream.height.map(|h| h as i32);
                            metadata.video_bitrate = stream.bit_rate.clone();
                            metadata.frame_rate =
                                Self::parse_ffmpeg_rational(&stream.avg_frame_rate);
                        }
                        Some("audio") => {
                            metadata.audio_codec = stream.codec_name.clone();
                            metadata.audio_bitrate = stream.bit_rate.clone();
                            metadata.sample_rate = stream.sample_rate.clone();
                        }
                        _ => {}
                    }
                }
            }
            Err(e) => {
                tracing::warn!("Could not analyze file with ffprobe: {e}");
            }
        }
    }

    /// WebP thumbnail for a video: an animated preview when ffmpeg can encode WebP,
    /// otherwise a still frame encoded by the `image` crate. Returns the thumbnail path.
    pub async fn generate_video_thumbnail(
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
                tracing::info!("Animated WebP preview unavailable ({reason}); using a still frame");
                let _ = tokio::fs::remove_file(&thumbnail_path).await;
            }
        }

        let frame = Self::extract_frame_png(filepath, max_width).await?;

        tokio::task::spawn_blocking(move || {
            let img = image::load_from_memory(&frame).map_err(ThumbnailService::failed)?;
            ThumbnailService::write(&thumbnail_path, &img).map_err(ThumbnailService::failed)
        })
        .await
        .map_err(|_| AppError::internal())?
    }

    /// Short animated WebP preview, encoded by ffmpeg (needs ffmpeg built with libwebp).
    async fn animated_preview(
        filepath: &str,
        thumbnail_path: &Path,
        max_width: u32,
    ) -> Result<(), String> {
        let output = Command::new("ffmpeg")
            .args(["-y", "-hide_banner", "-loglevel", "error"])
            .args(["-ss", "00:00:01", "-t", "3", "-i"])
            .arg(filepath)
            .args([
                "-vf",
                &format!("fps=10,scale={max_width}:-1:flags=lanczos"),
                "-loop",
                "0",
            ])
            .arg(thumbnail_path)
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|e| format!("could not run ffmpeg: {e}"))?;

        let produced = tokio::fs::metadata(thumbnail_path)
            .await
            .map(|m| m.len() > 0)
            .unwrap_or(false);

        if output.status.success() && produced {
            Ok(())
        } else {
            Err(last_line(&output.stderr))
        }
    }

    /// One frame as PNG on stdout; tries 1s in, then the first frame for very short clips.
    async fn extract_frame_png(filepath: &str, max_width: u32) -> Result<Vec<u8>, AppError> {
        let mut last_error = String::new();

        for seek in ["00:00:01", "00:00:00"] {
            let output = Command::new("ffmpeg")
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
                ])
                .stdin(Stdio::null())
                .output()
                .await
                .map_err(|e| {
                    tracing::warn!("Failed to run ffmpeg: {e}");
                    AppError::InternalServerError("Failed to generate thumbnail".into())
                })?;

            if output.status.success() && !output.stdout.is_empty() {
                return Ok(output.stdout);
            }

            last_error = last_line(&output.stderr);
        }

        tracing::warn!("ffmpeg could not extract a frame from {filepath}: {last_error}");
        Err(AppError::InternalServerError(
            "Failed to generate thumbnail".into(),
        ))
    }

    /// Decodes a still image the `image` crate can't read (e.g. HEIC) to a
    /// full-size, upright PPM; callers resize. Tiled HEIC (what iPhones produce)
    /// needs ffmpeg 7.1 or newer, which assembles the tiles with an internal
    /// filter graph, so no -vf scaling can be added here. Older versions return
    /// a single tile, which callers detect by aspect ratio.
    pub async fn decode_still_ppm(filepath: &str) -> Result<Vec<u8>, AppError> {
        let output = Command::new("ffmpeg")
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
            ])
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|e| {
                tracing::warn!("Failed to run ffmpeg: {e}");
                AppError::InternalServerError("Failed to decode image".into())
            })?;

        if output.status.success() && !output.stdout.is_empty() {
            return Ok(output.stdout);
        }

        tracing::warn!(
            "ffmpeg could not decode {filepath}: {}",
            last_line(&output.stderr)
        );
        Err(AppError::InternalServerError(
            "Failed to decode image".into(),
        ))
    }

    fn parse_ffmpeg_rational(rate: &str) -> Option<f32> {
        let parts: Vec<&str> = rate.split('/').collect();

        if parts.len() == 2 {
            if let (Ok(n), Ok(d)) = (parts[0].parse::<f32>(), parts[1].parse::<f32>()) {
                if d != 0.0 {
                    return Some(n / d);
                }
            }
        }
        None
    }
}

fn last_line(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("no output")
        .trim()
        .to_string()
}
