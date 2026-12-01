use axum::{body::Body, response::Response};
use hyper::{HeaderMap, StatusCode};
use std::path::Path;
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt, SeekFrom},
};
use tokio_util::io::ReaderStream;

use crate::errors::app_error::AppError;
use crate::media::{
    dtos::MediaDownloadPayloadDto,
    models::{MediaMetadataModel, MediaModel},
};

/// Largest chunk a client may request from the download endpoint.
pub const MAX_DOWNLOAD_CHUNK: usize = 8 * 1024 * 1024;

pub struct DownloadService {}

impl DownloadService {
    /// Returns the body, the number of bytes read, and the total file size.
    pub async fn download_chunk(
        file_path: &str,
        payload: &MediaDownloadPayloadDto,
    ) -> Result<(Body, usize, u64), AppError> {
        if payload.chunk_size == 0 || payload.chunk_size > MAX_DOWNLOAD_CHUNK {
            return Err(AppError::BadRequest(format!(
                "chunk_size must be between 1 and {MAX_DOWNLOAD_CHUNK}"
            )));
        }

        let mut file = File::open(file_path)
            .await
            .map_err(|_| AppError::NotFound("File not found".into()))?;
        let file_size = file.metadata().await?.len();

        if payload.offset >= file_size {
            return Err(AppError::EndOfFile);
        }

        file.seek(SeekFrom::Start(payload.offset)).await?;

        let to_read = (file_size - payload.offset).min(payload.chunk_size as u64) as usize;
        let mut buffer = vec![0u8; to_read];
        file.read_exact(&mut buffer).await?;

        Ok((Body::from(buffer), to_read, file_size))
    }

    pub async fn stream_media(
        media: MediaModel,
        metadata: Option<MediaMetadataModel>,
        headers: HeaderMap,
    ) -> Result<Response, AppError> {
        let mime_type = metadata
            .and_then(|m| m.mime_type)
            .unwrap_or_else(|| "application/octet-stream".to_string());

        Self::stream_file(Path::new(&media.filepath), &mime_type, &headers).await
    }

    /// Serves a file whole or, with a `Range` header, the requested part.
    pub async fn stream_file(
        path: &Path,
        mime_type: &str,
        headers: &HeaderMap,
    ) -> Result<Response, AppError> {
        let mut file = File::open(path)
            .await
            .map_err(|_| AppError::NotFound("File not found".into()))?;
        let file_size = file.metadata().await?.len();

        let range = headers.get("range").and_then(|h| h.to_str().ok());

        let Some(range) = range else {
            return Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", mime_type)
                .header("Content-Length", file_size.to_string())
                .header("Accept-Ranges", "bytes")
                .body(Body::from_stream(ReaderStream::new(file)))
                .map_err(|_| AppError::internal());
        };

        let (start, end) = parse_range(range, file_size)?;
        let length = end - start + 1;

        file.seek(SeekFrom::Start(start)).await?;
        let stream = ReaderStream::with_capacity(file.take(length), 64 * 1024);

        Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header("Content-Type", mime_type)
            .header("Content-Length", length.to_string())
            .header("Accept-Ranges", "bytes")
            .header("Content-Range", format!("bytes {start}-{end}/{file_size}"))
            .body(Body::from_stream(stream))
            .map_err(|_| AppError::internal())
    }

    pub async fn download_thumbnail(file_path: &Path) -> Result<Response, AppError> {
        Self::serve_file(file_path, "image/webp").await
    }

    /// Streams a whole file with the given content type.
    pub async fn serve_file(file_path: &Path, content_type: &str) -> Result<Response, AppError> {
        let file = File::open(file_path)
            .await
            .map_err(|_| AppError::NotFound("File not found".into()))?;
        let length = file.metadata().await?.len();

        Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", content_type)
            .header("Content-Length", length.to_string())
            .body(Body::from_stream(ReaderStream::new(file)))
            .map_err(|_| AppError::InternalServerError("Failed to build response".into()))
    }
}

/// Parses a single `bytes=` range into an inclusive `(start, end)` clamped to the file.
/// Supports `a-b`, `a-` and suffix `-n`. Unsatisfiable ranges yield 416.
fn parse_range(header: &str, file_size: u64) -> Result<(u64, u64), AppError> {
    let unsatisfiable = || AppError::RangeNotSatisfiable(file_size);

    let spec = header
        .trim()
        .strip_prefix("bytes=")
        .ok_or_else(unsatisfiable)?;

    // Multiple ranges are not supported; serve the first.
    let spec = spec.split(',').next().unwrap_or("").trim();
    let (start_str, end_str) = spec.split_once('-').ok_or_else(unsatisfiable)?;

    if file_size == 0 {
        return Err(unsatisfiable());
    }

    let last = file_size - 1;

    let (start, end) = if start_str.is_empty() {
        let suffix: u64 = end_str.parse().map_err(|_| unsatisfiable())?;
        if suffix == 0 {
            return Err(unsatisfiable());
        }
        (file_size.saturating_sub(suffix), last)
    } else {
        let start: u64 = start_str.parse().map_err(|_| unsatisfiable())?;
        let end = if end_str.is_empty() {
            last
        } else {
            end_str
                .parse::<u64>()
                .map_err(|_| unsatisfiable())?
                .min(last)
        };
        (start, end)
    };

    if start > end || start > last {
        return Err(unsatisfiable());
    }

    Ok((start, end))
}

#[cfg(test)]
mod tests {
    use super::parse_range;
    use crate::errors::app_error::AppError;

    fn ok(h: &str, size: u64) -> (u64, u64) {
        parse_range(h, size).unwrap()
    }

    fn is_416(h: &str, size: u64) -> bool {
        matches!(parse_range(h, size), Err(AppError::RangeNotSatisfiable(_)))
    }

    #[test]
    fn parses_ranges() {
        assert_eq!(ok("bytes=0-99", 1000), (0, 99));
        assert_eq!(ok("bytes=500-", 1000), (500, 999));
        assert_eq!(ok("bytes=-10", 1000), (990, 999));
        assert_eq!(ok("bytes=-5000", 1000), (0, 999));
        assert_eq!(ok("bytes=900-5000", 1000), (900, 999));
    }

    #[test]
    fn rejects_unsatisfiable() {
        assert!(is_416("bytes=1000-", 1000));
        assert!(is_416("bytes=50-10", 1000));
        assert!(is_416("bytes=0-", 0));
        assert!(is_416("bytes=-0", 1000));
        assert!(is_416("items=0-1", 1000));
        assert!(is_416("bytes=abc-", 1000));
    }
}
