//! Browser-friendly copies of videos.
//!
//! iPhones record HEVC in `.mov` files. Safari plays those, but Chrome and
//! Firefox often can't (no HEVC decoder, or no QuickTime support). Each video
//! is checked once in the background: one that plays everywhere is left as it
//! is; any other gets an H.264/AAC MP4 copy at `previews/{stem}.mp4`, which
//! `/media/{id}/stream` then serves. Originals are never changed, and
//! downloads and zips always use them.

use ffprobe::FfProbe;
use mainstay::serve::Stop;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{process::Command, sync::Notify};

use crate::app::AppState;
use crate::errors::app_error::AppError;
use crate::media::{
    enums::media_type_enum::MediaTypeEnum,
    models::MediaModel,
    services::{FileService, MediaMetadataService, VideoService},
};
use crate::storage::services::{Folder, FolderService};
use crate::user::models::UserModel;
use crate::utility::program;

/// Value of `media_metadata.playback`.
pub const PLAYBACK_ORIGINAL: &str = "original";
pub const PLAYBACK_CONVERTED: &str = "converted";
pub const PLAYBACK_FAILED: &str = "failed";

/// The shorter side of a converted video is at most this many pixels
/// (1080p), which keeps copies small and conversions quick on a NAS.
const MAX_SHORT_SIDE: u32 = 1080;

/// How often the worker looks for work even without being woken, so media
/// that was missed (e.g. restored from the trash on another path) is caught.
const IDLE_RECHECK: Duration = Duration::from_secs(60 * 60);

/// What ffprobe says about a video, plus its sniffed MIME type.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoProbe {
    pub mime_type: String,
    pub video_codec: Option<String>,
    pub pix_fmt: Option<String>,
    pub audio_codec: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Track {
    /// Copied unchanged into the MP4.
    Copy,
    /// Re-encoded (video to H.264, audio to AAC).
    Encode,
}

/// How to make the browser-friendly copy. `audio` is `None` for silent videos.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConversionPlan {
    pub video: Track,
    pub audio: Option<Track>,
}

/// Wakes the background converter after an upload, restore or repair.
#[derive(Debug, Clone, Default)]
pub struct PlaybackQueue(Arc<Notify>);

impl PlaybackQueue {
    pub fn wake(&self) {
        // Stores a permit if the worker is busy, so nothing is missed.
        self.0.notify_one();
    }
}

pub struct PlaybackService {}

impl PlaybackService {
    /// `None` when the original already plays in every current browser;
    /// otherwise how to make an MP4 that does.
    pub fn plan(probe: &VideoProbe) -> Option<ConversionPlan> {
        let video = probe.video_codec.as_deref().unwrap_or_default();
        let audio = probe.audio_codec.as_deref();
        // 10-bit or 4:2:2 H.264 has the right name but browsers can't decode it.
        let h264_8bit = video == "h264"
            && matches!(
                probe.pix_fmt.as_deref(),
                Some("yuv420p" | "yuvj420p") | None
            );

        let plays_as_is = match probe.mime_type.as_str() {
            "video/mp4" => h264_8bit && matches!(audio, None | Some("aac" | "mp3")),
            "video/webm" => {
                matches!(video, "vp8" | "vp9" | "av1")
                    && matches!(audio, None | Some("opus" | "vorbis"))
            }
            _ => false,
        };
        if plays_as_is {
            return None;
        }

        Some(ConversionPlan {
            // H.264 in a .mov only needs a new container: fast, and lossless.
            video: if h264_8bit {
                Track::Copy
            } else {
                Track::Encode
            },
            audio: audio.map(|codec| match codec {
                "aac" | "mp3" => Track::Copy,
                _ => Track::Encode,
            }),
        })
    }

    /// ffmpeg arguments that turn `input` into the MP4 at `output`.
    pub fn ffmpeg_args(plan: ConversionPlan, input: &Path, output: &Path) -> Vec<String> {
        let mut args: Vec<String> = ["-y", "-hide_banner", "-loglevel", "error", "-i"]
            .map(String::from)
            .to_vec();
        args.push(input.to_string_lossy().into_owned());

        // Only the first video and audio track: iPhone .mov files also carry
        // metadata tracks the MP4 muxer rejects.
        args.extend(["-map", "0:v:0", "-map", "0:a:0?", "-sn", "-dn"].map(String::from));

        match plan.video {
            Track::Copy => args.extend(["-c:v", "copy"].map(String::from)),
            Track::Encode => {
                let s = MAX_SHORT_SIDE;
                // ffmpeg turns the picture upright first (iPhone portrait
                // videos are stored sideways with a rotation tag), then the
                // shorter side is capped, keeping even dimensions.
                let scale =
                    format!("scale='if(gt(iw,ih),-2,min({s},iw))':'if(gt(iw,ih),min({s},ih),-2)'");
                args.extend(
                    [
                        "-vf",
                        &scale,
                        "-c:v",
                        "libx264",
                        "-preset",
                        "veryfast",
                        "-crf",
                        "23",
                        "-pix_fmt",
                        "yuv420p",
                        // iPhone HDR (HLG) is shown as standard range; HLG is
                        // made to look right that way.
                        "-color_primaries",
                        "bt709",
                        "-color_trc",
                        "bt709",
                        "-colorspace",
                        "bt709",
                    ]
                    .map(String::from),
                );
            }
        }
        match plan.audio {
            Some(Track::Copy) => args.extend(["-c:a", "copy"].map(String::from)),
            Some(Track::Encode) => args.extend(["-c:a", "aac", "-b:a", "160k"].map(String::from)),
            None => {}
        }

        // Moves the index to the front, so playback starts before the whole
        // file has downloaded.
        args.extend(["-movflags", "+faststart", "-f", "mp4"].map(String::from));
        args.push(output.to_string_lossy().into_owned());
        args
    }

    /// Checks and converts videos: everything not looked at yet now, then whatever
    /// `AppState::playback` wakes it for. Ends only with an error, or without a usable ffmpeg.
    pub async fn keep_up(state: Arc<AppState>) -> Result<(), AppError> {
        if !ffmpeg_can_encode().await {
            tracing::warn!(
                "ffmpeg with libx264 not found: videos won't get browser-friendly copies"
            );
            return Ok(());
        }
        loop {
            let n = Self::run_pending(&state.db, &state.upload_dir, &state.stop).await?;
            if n > 0 {
                tracing::info!("Prepared {n} video(s) for browser playback");
            }
            let _ = tokio::time::timeout(IDLE_RECHECK, state.playback.0.notified()).await;
        }
    }

    /// Checks every live video not looked at yet, one at a time, converting
    /// those that need it. Videos whose original is missing are skipped and
    /// tried again on the next pass (the disk may not be mounted yet).
    /// Returns how many were checked.
    ///
    /// A conversion cut off by the server stopping is left to be done again.
    pub async fn run_pending(
        pool: &sqlx::PgPool,
        upload_dir: &Path,
        stop: &Stop,
    ) -> Result<usize, AppError> {
        let mut checked = 0;
        let mut after = 0;
        // One row per query, so media uploaded meanwhile is included and
        // media deleted meanwhile is not.
        while let Some(media) = sqlx::query_as!(
            MediaModel,
            r#"select a.* from media a
               join media_metadata b on a.id = b.media_id and b.deleted_at is null
               where a.deleted_at is null and a.trashed_at is null
                 and a.media_type = $1 and b.playback is null and a.id > $2
               order by a.id
               limit 1"#,
            MediaTypeEnum::Video as i32,
            after
        )
        .fetch_optional(pool)
        .await?
        {
            after = media.id;
            if !tokio::fs::try_exists(&media.filepath)
                .await
                .unwrap_or(false)
            {
                tracing::debug!("Original of video {} is missing; trying later", media.id);
                continue;
            }
            let disk = FolderService::check(pool, Folder::Uploads, upload_dir).await?;
            let user = sqlx::query_as!(
                UserModel,
                r#"select * from users where id = $1"#,
                media.user_id
            )
            .fetch_one(pool)
            .await?;

            let playback = Self::prepare(pool, upload_dir, &user, &media).await;
            if playback == PLAYBACK_FAILED && program::is_stopping(stop).await {
                return Ok(checked);
            }
            // A failure without the disk says nothing about the video.
            disk.check().await?;
            let updated = sqlx::query!(
                r#"update media_metadata set playback = $2, updated_at = now()
                   where media_id = $1 and deleted_at is null
                     and exists (select 1 from media
                                 where id = $1 and deleted_at is null)"#,
                media.id,
                playback
            )
            .execute(pool)
            .await?
            .rows_affected();

            if updated == 0 {
                // Deleted for good while converting: don't leave the copy behind.
                if let Ok(path) = FileService::playback_path(upload_dir, &user, &media.filename) {
                    let _ = tokio::fs::remove_file(path).await;
                }
            }
            checked += 1;
        }
        Ok(checked)
    }

    /// Decides and, if needed, converts; returns the `playback` value to store.
    async fn prepare(
        pool: &sqlx::PgPool,
        upload_dir: &Path,
        user: &UserModel,
        media: &MediaModel,
    ) -> &'static str {
        let mime_type = MediaMetadataService::get_metadata_for_media(pool, media.id)
            .await
            .ok()
            .and_then(|m| m.mime_type)
            .unwrap_or_default();

        let input = PathBuf::from(&media.filepath);
        let probe = VideoService::probe(&input)
            .await
            .ok()
            .flatten()
            .and_then(|info| describe(info, mime_type));
        let Some(probe) = probe else {
            tracing::warn!("Can't read video {} for playback", media.id);
            return PLAYBACK_FAILED;
        };

        let Some(plan) = Self::plan(&probe) else {
            return PLAYBACK_ORIGINAL;
        };

        let Ok(output) = FileService::playback_path(upload_dir, user, &media.filename) else {
            return PLAYBACK_FAILED;
        };
        let started = std::time::Instant::now();
        match convert(plan, &input, &output).await {
            Ok(()) => {
                tracing::info!(
                    "Made a browser-friendly copy of video {} ({:?}) in {:.1}s",
                    media.id,
                    plan,
                    started.elapsed().as_secs_f64()
                );
                PLAYBACK_CONVERTED
            }
            Err(e) => {
                tracing::warn!("Couldn't convert video {} for browsers: {e}", media.id);
                PLAYBACK_FAILED
            }
        }
    }
}

/// `None` if there is no video in the file.
fn describe(info: FfProbe, mime_type: String) -> Option<VideoProbe> {
    let mut probe = VideoProbe {
        mime_type,
        ..Default::default()
    };
    for stream in info.streams {
        match stream.codec_type.as_deref() {
            Some("video") if probe.video_codec.is_none() => {
                probe.video_codec = stream.codec_name;
                probe.pix_fmt = stream.pix_fmt;
            }
            Some("audio") if probe.audio_codec.is_none() => {
                probe.audio_codec = stream.codec_name;
            }
            _ => {}
        }
    }
    probe.video_codec.is_some().then_some(probe)
}

/// Writes through a `.part` file, so a half-made copy is never served.
async fn convert(plan: ConversionPlan, input: &Path, output: &Path) -> Result<(), String> {
    if let Some(parent) = output.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| e.to_string())?;
    }
    let partial = output.with_extension("mp4.part");

    let args = PlaybackService::ffmpeg_args(plan, input, &partial);
    let result = program::output(Command::new("ffmpeg").args(args))
        .await
        .map_err(|e| format!("could not run ffmpeg: {e}"))?;

    let made = tokio::fs::metadata(&partial)
        .await
        .is_ok_and(|m| m.len() > 0);
    if !result.status.success() || !made {
        let _ = tokio::fs::remove_file(&partial).await;
        let stderr = String::from_utf8_lossy(&result.stderr);
        let reason = stderr.lines().rev().find(|l| !l.trim().is_empty());
        return Err(reason.unwrap_or("ffmpeg failed").trim().to_string());
    }

    tokio::fs::rename(&partial, output)
        .await
        .map_err(|e| e.to_string())
}

/// Whether ffmpeg is installed with the H.264 encoder conversions use.
async fn ffmpeg_can_encode() -> bool {
    program::output(Command::new("ffmpeg").args(["-hide_banner", "-encoders"]))
        .await
        .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains("libx264"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(mime: &str, video: &str, pix: &str, audio: Option<&str>) -> VideoProbe {
        VideoProbe {
            mime_type: mime.into(),
            video_codec: Some(video.into()),
            pix_fmt: Some(pix.into()),
            audio_codec: audio.map(Into::into),
        }
    }

    #[test]
    fn browser_ready_videos_are_left_alone() {
        for p in [
            probe("video/mp4", "h264", "yuv420p", Some("aac")),
            probe("video/mp4", "h264", "yuvj420p", None),
            probe("video/webm", "vp9", "yuv420p", Some("opus")),
            probe("video/webm", "av1", "yuv420p10le", None),
        ] {
            assert_eq!(PlaybackService::plan(&p), None, "{p:?}");
        }
    }

    #[test]
    fn iphone_hevc_is_re_encoded() {
        let p = probe("video/quicktime", "hevc", "yuv420p10le", Some("aac"));
        assert_eq!(
            PlaybackService::plan(&p),
            Some(ConversionPlan {
                video: Track::Encode,
                audio: Some(Track::Copy)
            })
        );
        // HEVC in an .mp4 still needs it.
        let p = probe("video/mp4", "hevc", "yuv420p", None);
        assert_eq!(
            PlaybackService::plan(&p),
            Some(ConversionPlan {
                video: Track::Encode,
                audio: None
            })
        );
    }

    #[test]
    fn h264_mov_is_only_repackaged() {
        let p = probe("video/quicktime", "h264", "yuv420p", Some("aac"));
        assert_eq!(
            PlaybackService::plan(&p),
            Some(ConversionPlan {
                video: Track::Copy,
                audio: Some(Track::Copy)
            })
        );
    }

    #[test]
    fn unplayable_variants_are_re_encoded() {
        // 10-bit H.264 and PCM audio.
        let p = probe("video/mp4", "h264", "yuv420p10le", Some("pcm_s16le"));
        assert_eq!(
            PlaybackService::plan(&p),
            Some(ConversionPlan {
                video: Track::Encode,
                audio: Some(Track::Encode)
            })
        );
        // AVI, MPEG-4 Part 2.
        let p = probe("video/x-msvideo", "mpeg4", "yuv420p", Some("mp3"));
        assert_eq!(
            PlaybackService::plan(&p).map(|p| p.video),
            Some(Track::Encode)
        );
    }

    #[test]
    fn ffmpeg_args_drop_extra_tracks_and_start_fast() {
        let plan = ConversionPlan {
            video: Track::Encode,
            audio: None,
        };
        let args = PlaybackService::ffmpeg_args(plan, Path::new("in.mov"), Path::new("out.part"));
        let joined = args.join(" ");
        assert!(joined.contains("-map 0:v:0 -map 0:a:0?"), "{joined}");
        assert!(joined.contains("-c:v libx264"), "{joined}");
        assert!(joined.contains("+faststart"), "{joined}");
        assert!(!joined.contains("-c:a"), "{joined}");
        assert_eq!(args.last().unwrap(), "out.part");
    }
}
