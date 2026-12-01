use axum::{
    extract::{multipart::MultipartError, Multipart},
    http::StatusCode,
    Json,
};
use std::path::{Path, PathBuf};
use tokio::{fs, io::AsyncWriteExt};

use crate::app::AppState;
use crate::config::get_default_timezone;
use crate::errors::app_error::AppError;
use crate::media::{
    dtos::UploadResponseDto,
    enums::media_type_enum::MediaTypeEnum,
    models::MediaMetadataModel,
    services::{
        CaptureDateService, DeviceDetailsService, FileDates, FileService, LivePhotoService,
        MediaMetadataService, MediaService, PhotoService, SimilarService, ThumbnailService,
        TrashService, VideoService, THUMBNAIL_SIZE,
    },
};
use crate::storage::services::{DiskService, IntegrityService};
use crate::user::{models::UserModel, services::UserService};

/// Longest accepted client upload id.
const MAX_UPLOAD_ID_LEN: usize = 128;

/// Upper bound on chunks per file; with the default 16 MiB chunk limit this is ~1.6 TB.
pub const MAX_TOTAL_CHUNKS: usize = 100_000;

pub struct UploadService {}

enum UploadOutcome {
    Created {
        media_id: i32,
    },
    /// The user already has a file with the same SHA-256; the new copy was discarded.
    /// `restored`: that media was in the trash and has been taken out.
    /// `repaired`: its stored file was missing or damaged and the new copy
    /// replaced it.
    Duplicate {
        media_id: i32,
        restored: bool,
        repaired: bool,
    },
}

/// Keeps the body-limit rejection as 413 instead of folding it into a generic 400.
fn multipart_error(error: MultipartError, message: &str) -> AppError {
    if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
        AppError::PayloadTooLarge("Chunk exceeds the maximum upload size".into())
    } else {
        AppError::BadRequest(message.to_string())
    }
}

struct ChunkUpload {
    original_file_name: String,
    /// Optional client id for this upload; older clients don't send one.
    upload_id: Option<String>,
    chunk_number: usize,
    total_chunks: usize,
    chunk_data: Vec<u8>,
    /// The file's last-modified time from the browser, a fallback date.
    last_modified: Option<chrono::DateTime<chrono::Utc>>,
}

impl UploadService {
    pub async fn upload_chunk(
        state: &AppState,
        user: &UserModel,
        multipart: Multipart,
    ) -> Result<Json<UploadResponseDto>, AppError> {
        let upload = Self::parse_multipart(multipart).await?;

        DiskService::ensure_space(
            &state.upload_dir,
            upload.chunk_data.len() as u64,
            state.min_free_bytes,
        )?;

        let user_dir = UserService::create_user_directory(&state.upload_dir, user).await?;
        let session_key = FileService::upload_session_key(
            &upload.original_file_name,
            upload.total_chunks,
            upload.upload_id.as_deref(),
        );
        let temp_dir = user_dir.join("temp").join(&session_key);

        fs::create_dir_all(&temp_dir).await?;

        // Write to a .part file and rename, so a half-written chunk is never counted.
        let chunk_path = temp_dir.join(format!("chunk_{}", upload.chunk_number));
        let part_path = temp_dir.join(format!("chunk_{}.part", upload.chunk_number));
        fs::write(&part_path, &upload.chunk_data).await?;
        fs::rename(&part_path, &chunk_path).await?;

        let mut response = UploadResponseDto {
            success: true,
            message: "Chunk uploaded".into(),
            chunk_received: upload.chunk_number,
            file_id: None,
            media_id: None,
            duplicate: false,
            restored: false,
            repaired: false,
        };

        if let Some(file_size) = Self::complete_upload_size(&temp_dir, upload.total_chunks).await? {
            // Assembly writes a second copy of the file. Refusing here keeps the
            // chunks, so resending the last chunk finishes once space is freed.
            DiskService::ensure_space(&state.upload_dir, file_size, state.min_free_bytes)?;

            // Claim the assembly atomically: only one concurrent request wins the rename.
            let assembling_dir = user_dir
                .join("temp")
                .join(format!("{session_key}.assembling"));

            if fs::rename(&temp_dir, &assembling_dir).await.is_ok() {
                let file_name = FileService::sanitize_filename(&upload.original_file_name);
                let final_path = user_dir.join(&file_name);

                let result = Self::finalize_upload(
                    state,
                    user,
                    &assembling_dir,
                    &final_path,
                    &file_name,
                    &upload,
                )
                .await;

                let _ = fs::remove_dir_all(&assembling_dir).await;

                match result {
                    Ok(UploadOutcome::Created { media_id }) => {
                        response.message = "Upload complete".into();
                        response.file_id = Some(file_name);
                        response.media_id = Some(media_id);
                    }
                    Ok(UploadOutcome::Duplicate {
                        media_id,
                        restored,
                        repaired,
                    }) => {
                        // Gone already if it was used for the repair.
                        let _ = fs::remove_file(&final_path).await;
                        response.message = match (repaired, restored) {
                            (true, _) => "Repaired the stored copy".into(),
                            (false, true) => "Restored from trash".into(),
                            (false, false) => "Already backed up".into(),
                        };
                        response.media_id = Some(media_id);
                        response.duplicate = true;
                        response.restored = restored;
                        response.repaired = repaired;
                    }
                    Err(e) => {
                        let _ = fs::remove_file(&final_path).await;
                        return Err(e);
                    }
                }
            }
        }

        Ok(Json(response))
    }

    async fn parse_multipart(mut multipart: Multipart) -> Result<ChunkUpload, AppError> {
        let mut original_file_name = String::new();
        let mut upload_id: Option<String> = None;
        let mut chunk_number: Option<usize> = None;
        let mut total_chunks: Option<usize> = None;
        let mut chunk_data = Vec::new();
        let mut last_modified = None;

        let bad_request = |msg: &str| AppError::BadRequest(msg.to_string());

        while let Some(field) = multipart
            .next_field()
            .await
            .map_err(|e| multipart_error(e, "Invalid multipart body"))?
        {
            match field.name().unwrap_or_default() {
                "fileName" => {
                    original_file_name = field
                        .text()
                        .await
                        .map_err(|e| multipart_error(e, "Invalid fileName"))?;
                }
                "uploadId" => {
                    let text = field
                        .text()
                        .await
                        .map_err(|e| multipart_error(e, "Invalid uploadId"))?;
                    upload_id = Some(text.trim().to_string());
                }
                "chunkNumber" => {
                    let text = field.text().await.unwrap_or_default();
                    chunk_number = Some(
                        text.trim()
                            .parse()
                            .map_err(|_| bad_request("Invalid chunkNumber"))?,
                    );
                }
                "totalChunks" => {
                    let text = field.text().await.unwrap_or_default();
                    total_chunks = Some(
                        text.trim()
                            .parse()
                            .map_err(|_| bad_request("Invalid totalChunks"))?,
                    );
                }
                // Milliseconds since the epoch; only a hint, so unreadable
                // values are ignored rather than refused.
                "lastModified" => {
                    last_modified = field
                        .text()
                        .await
                        .ok()
                        .and_then(|t| t.trim().parse::<i64>().ok())
                        .and_then(chrono::DateTime::from_timestamp_millis);
                }
                "chunk" => {
                    chunk_data = field
                        .bytes()
                        .await
                        .map_err(|e| multipart_error(e, "Invalid chunk data"))?
                        .to_vec();
                }
                _ => {}
            }
        }

        if original_file_name.trim().is_empty() || chunk_data.is_empty() {
            return Err(bad_request("Missing file name or chunk data"));
        }

        let total_chunks = total_chunks.ok_or_else(|| bad_request("Missing totalChunks"))?;
        let chunk_number = chunk_number.ok_or_else(|| bad_request("Missing chunkNumber"))?;

        if total_chunks == 0 || total_chunks > MAX_TOTAL_CHUNKS {
            return Err(bad_request("totalChunks out of range"));
        }

        if chunk_number >= total_chunks {
            return Err(bad_request("chunkNumber must be less than totalChunks"));
        }

        if let Some(id) = &upload_id {
            let valid = !id.is_empty()
                && id.len() <= MAX_UPLOAD_ID_LEN
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');

            if !valid {
                return Err(bad_request(
                    "uploadId must be 1-128 characters of letters, digits, '-' or '_'",
                ));
            }
        }

        Ok(ChunkUpload {
            original_file_name,
            upload_id,
            chunk_number,
            total_chunks,
            chunk_data,
            last_modified,
        })
    }

    /// The assembled file's size once every chunk has arrived, else `None`.
    /// Only valid `chunk_{0..total}` files are ever written to the temp dir, so
    /// counting them is enough to know every chunk has arrived.
    async fn complete_upload_size(
        temp_dir: &Path,
        total_chunks: usize,
    ) -> Result<Option<u64>, AppError> {
        let mut entries = fs::read_dir(temp_dir).await?;
        let mut count = 0;
        let mut size = 0;

        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            let name = name.to_string_lossy();

            if name.starts_with("chunk_") && !name.ends_with(".part") {
                count += 1;
                size += entry.metadata().await.map(|m| m.len()).unwrap_or(0);
            }
        }

        Ok((count == total_chunks).then_some(size))
    }

    async fn finalize_upload(
        state: &AppState,
        user: &UserModel,
        chunks_dir: &Path,
        final_path: &Path,
        file_name: &str,
        upload: &ChunkUpload,
    ) -> Result<UploadOutcome, AppError> {
        Self::assemble_file(chunks_dir, final_path, upload.total_chunks).await?;

        let final_path_str = final_path.to_string_lossy().to_string();
        let metadata = Self::extract_metadata(
            final_path.to_path_buf(),
            upload.original_file_name.clone(),
            upload.last_modified,
        )
        .await?;

        if let Some(hash) = metadata.hash.as_deref() {
            if let Some((existing, in_trash)) =
                MediaService::find_by_hash(&state.db, user.id, hash).await?
            {
                tracing::info!(
                    "Duplicate upload by user {} matches media {existing}{}",
                    user.id,
                    if in_trash {
                        " (restored from trash)"
                    } else {
                        ""
                    }
                );

                let repaired =
                    Self::repair_if_damaged(state, user, existing, final_path, &metadata).await?;

                // Uploading a trashed file again means the user wants it back.
                let restored =
                    in_trash && TrashService::restore(&state.db, existing, user.id).await?;
                if restored {
                    // A restored video may still need a playback copy.
                    state.playback.wake();
                }

                return Ok(UploadOutcome::Duplicate {
                    media_id: existing,
                    restored,
                    repaired,
                });
            }
        }

        let mime_type = metadata
            .mime_type
            .clone()
            .unwrap_or_else(|| "application/octet-stream".into());
        let media_type = MediaTypeEnum::from_mime(&mime_type);

        let media = MediaService::create_media(
            &state.db,
            user,
            file_name,
            &final_path_str,
            media_type.clone() as i32,
        )
        .await?;

        if let Err(e) = MediaMetadataService::create_metadata(&state.db, &media, &metadata).await {
            tracing::error!("Failed to save metadata for media {}: {e}", media.id);
        } else if let Some(id) = &metadata.content_identifier {
            // The other half of a Live Photo may already be here.
            if let Err(e) = LivePhotoService::pair(&state.db, &media, id).await {
                tracing::warn!("Couldn't link Live Photo {}: {e:?}", media.id);
            }
        }

        let thumbnail_path = FileService::thumbnail_path(&state.upload_dir, user, file_name)?;
        let thumbnail = match media_type {
            MediaTypeEnum::Photo => {
                let expected = PhotoService::expected_dims(metadata.width, metadata.height);

                // Formats like HEIC get a browser-viewable copy now, so the
                // first view doesn't wait for a conversion.
                if !PhotoService::is_browser_displayable(&mime_type) {
                    let preview_path =
                        FileService::preview_path(&state.upload_dir, user, file_name, 0)?;
                    if let Err(e) = PhotoService::generate_photo_preview(
                        &final_path_str,
                        preview_path,
                        expected,
                        0,
                    )
                    .await
                    {
                        tracing::warn!("Preview generation failed for media {}: {e:?}", media.id);
                    }
                }

                Some(
                    PhotoService::generate_photo_thumbnail(
                        &final_path_str,
                        thumbnail_path,
                        expected,
                        0,
                    )
                    .await,
                )
            }
            MediaTypeEnum::Video => Some(
                VideoService::generate_video_thumbnail(
                    &final_path_str,
                    thumbnail_path,
                    THUMBNAIL_SIZE,
                )
                .await,
            ),
            MediaTypeEnum::Unknown => None,
        };

        if let Some(Ok(path)) = &thumbnail {
            ThumbnailService::remember_size(&state.db, media.id, path).await;
        }
        match thumbnail {
            Some(Ok(path)) if media_type == MediaTypeEnum::Photo => {
                SimilarService::record_thumbnail(&state.db, media.id, path).await;
            }
            // Thumbnails are regenerated on demand, so this is not fatal.
            Some(Err(e)) => {
                tracing::warn!("Thumbnail generation failed for media {}: {e:?}", media.id);
            }
            _ => {}
        }

        if media_type == MediaTypeEnum::Video {
            // Browser-friendly copy, made in the background.
            state.playback.wake();
        }

        Ok(UploadOutcome::Created { media_id: media.id })
    }

    /// If the stored copy of `media_id` is missing or no longer matches its
    /// recorded size and hash, moves the newly uploaded identical file
    /// (`new_file`) into its place. Returns whether it did.
    async fn repair_if_damaged(
        state: &AppState,
        user: &UserModel,
        media_id: i32,
        new_file: &Path,
        metadata: &MediaMetadataModel,
    ) -> Result<bool, AppError> {
        let existing = MediaService::check_media_access(&state.db, media_id, user.id).await?;
        let stored = PathBuf::from(&existing.filepath);

        let Some(problem) =
            IntegrityService::check_file(stored.clone(), metadata.size, metadata.hash.clone())
                .await
        else {
            return Ok(false);
        };

        tracing::warn!(
            "Repairing media {media_id} from a re-upload: {}",
            problem.detail
        );

        if let Some(parent) = stored.parent() {
            fs::create_dir_all(parent).await?;
        }
        // Same folder, so this is a rename on one filesystem: never a
        // half-written file in place of the old one.
        fs::rename(new_file, &stored).await?;

        // The thumbnail, previews and playback copy may have been made from
        // the damaged copy.
        for derived in FileService::derived_paths(&state.upload_dir, user, &existing.filename) {
            let _ = fs::remove_file(derived).await;
        }
        if existing.media_type == MediaTypeEnum::Video {
            MediaMetadataService::reset_playback(&state.db, media_id).await?;
            state.playback.wake();
        }

        IntegrityService::clear_media_issues(&state.db, media_id).await?;

        Ok(true)
    }

    async fn assemble_file(
        chunks_dir: &Path,
        output_path: &Path,
        total_chunks: usize,
    ) -> Result<(), AppError> {
        let mut output_file = fs::File::create(output_path).await?;

        for chunk_number in 0..total_chunks {
            let mut chunk =
                fs::File::open(chunks_dir.join(format!("chunk_{chunk_number}"))).await?;
            tokio::io::copy(&mut chunk, &mut output_file).await?;
        }

        output_file.flush().await?;

        Ok(())
    }

    /// MIME sniffing, EXIF/ffprobe and hashing are all blocking, so run them off the runtime.
    async fn extract_metadata(
        filepath: PathBuf,
        original_filename: String,
        last_modified: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<MediaMetadataModel, AppError> {
        tokio::task::spawn_blocking(move || -> Result<MediaMetadataModel, AppError> {
            let path = filepath.to_string_lossy().to_string();

            let mime_type = infer::get_from_path(&filepath)?
                .map(|t| t.mime_type().to_string())
                .unwrap_or_else(|| "application/octet-stream".to_string());

            let size = std::fs::metadata(&filepath)?.len() as i64;

            let mut metadata = MediaMetadataModel {
                mime_type: Some(mime_type.clone()),
                size: Some(size),
                original_filename: Some(original_filename),
                file_modified_at: last_modified,
                ..Default::default()
            };

            let dates = if mime_type.starts_with("image/") {
                PhotoService::extract_photo_metadata(&path, &mut metadata)
            } else if mime_type.starts_with("video/") {
                VideoService::extract_video_metadata(&path, &mut metadata)
            } else {
                FileDates::default()
            };
            CaptureDateService::apply(&mut metadata, dates, get_default_timezone());
            metadata.subtypes = DeviceDetailsService::guess_subtypes(
                metadata.original_filename.as_deref().unwrap_or_default(),
                &mime_type,
                metadata.camera_make.as_deref(),
            );

            if let Ok(hash) = FileService::generate_file_hash(&path) {
                metadata.hash = Some(hash);
            }

            Ok(metadata)
        })
        .await
        .map_err(|_| AppError::internal())?
    }
}
