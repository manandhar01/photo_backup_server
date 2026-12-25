use axum::{
    extract::{Multipart, multipart::MultipartError},
    http::StatusCode,
};
use tokio::fs;

use crate::app::AppState;
use crate::errors::app_error::AppError;
use crate::errors::extract::Json;
use crate::media::{
    dtos::UploadResponseDto,
    services::{FileService, FinishService, FinishedUpload, UploadNote},
};
use crate::storage::services::DiskService;
use crate::user::{models::UserModel, services::UserService};

/// Longest accepted client upload id.
const MAX_UPLOAD_ID_LEN: usize = 128;

/// Upper bound on chunks per file; with the default 16 MiB chunk limit this is ~1.6 TB.
pub const MAX_TOTAL_CHUNKS: usize = 100_000;

pub struct UploadService {}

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
        let (number, total) = (upload.chunk_number, upload.total_chunks);

        state.check_uploads().await?;
        DiskService::ensure_space(
            &state.upload_dir,
            upload.chunk_data.len() as u64,
            state.min_free_bytes,
        )?;

        let user_dir = UserService::create_user_directory(&state.upload_dir, user).await?;
        let temp_dir = user_dir.join("temp");
        fs::create_dir_all(&temp_dir).await?;
        let key = FileService::upload_session_key(
            &upload.original_file_name,
            total,
            upload.upload_id.as_deref(),
        );
        // For the last chunk of a named upload: it may be sent again after a lost answer.
        let earlier = async || {
            if upload.upload_id.is_none() || number != total - 1 {
                return Ok(None);
            }
            let chunk = &upload.chunk_data;
            FinishService::earlier_result(state, user, &temp_dir, &key, number, chunk).await
        };

        // A one-chunk upload being finished: join it. One already finished is simply stored
        // again, which finds, restores or repairs the photo.
        if total == 1
            && let Some(result) = earlier().await?
        {
            return Ok(Json(Self::finished(number, result)));
        }

        let dir = FinishService::receiving_dir(&temp_dir, &key, total);
        let note = UploadNote {
            original_file_name: upload.original_file_name.clone(),
            total_chunks: total,
            last_modified: upload.last_modified,
            has_upload_id: upload.upload_id.is_some(),
            stored_name: None,
        };
        FinishService::save_chunk(&dir, &note, number, upload.chunk_data.clone()).await?;

        if let Some(size) = FinishService::complete_size(&dir, total).await? {
            // Finishing writes a second copy of the file. Refusing here keeps the
            // chunks, so resending the last chunk finishes once space is freed.
            DiskService::ensure_space(&state.upload_dir, size, state.min_free_bytes)?;
            if let Some(result) = FinishService::claim_and_finish(state, user, &dir).await? {
                return Ok(Json(Self::finished(number, result)));
            }
        }

        if total > 1
            && let Some(result) = earlier().await?
        {
            // Only what was sent again.
            let _ = fs::remove_dir_all(&dir).await;
            return Ok(Json(Self::finished(number, result)));
        }

        Ok(Json(UploadResponseDto {
            success: true,
            message: "Chunk uploaded".into(),
            chunk_received: number,
            file_id: None,
            media_id: None,
            duplicate: false,
            restored: false,
            repaired: false,
        }))
    }

    fn finished(chunk_received: usize, result: FinishedUpload) -> UploadResponseDto {
        let message = match (result.duplicate, result.repaired, result.restored) {
            (false, ..) => "Upload complete",
            (true, true, _) => "Repaired the stored copy",
            (true, false, true) => "Restored from trash",
            (true, false, false) => "Already backed up",
        };
        UploadResponseDto {
            success: true,
            message: message.into(),
            chunk_received,
            file_id: result.file_id,
            media_id: Some(result.media_id),
            duplicate: result.duplicate,
            restored: result.restored,
            repaired: result.repaired,
        }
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
}
