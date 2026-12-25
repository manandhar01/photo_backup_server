use axum::response::{IntoResponse, Response};

use crate::errors::error_response_dto::ErrorResponseDto;

#[derive(Debug, Clone)]
pub enum AppError {
    BadRequest(String),
    Unauthorized(String),
    /// Signed in, but not allowed (e.g. admin only).
    Forbidden(String),
    NotFound(String),
    Conflict(String),
    PayloadTooLarge(String),
    RangeNotSatisfiable(u64),
    /// The server is too low on disk space to accept more data.
    InsufficientStorage(String),
    InternalServerError(String),
    EndOfFile,
}

impl AppError {
    pub fn internal() -> Self {
        AppError::InternalServerError("Something went wrong".into())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        if let AppError::RangeNotSatisfiable(size) = self {
            return Response::builder()
                .status(hyper::StatusCode::RANGE_NOT_SATISFIABLE)
                .header("Content-Range", format!("bytes */{size}"))
                .body(axum::body::Body::empty())
                .unwrap_or_else(|_| AppError::internal().into_response());
        }

        ErrorResponseDto::from(self).into_response()
    }
}

impl From<sqlx::Error> for AppError {
    fn from(error: sqlx::Error) -> Self {
        match &error {
            sqlx::Error::RowNotFound => AppError::NotFound("Not found".into()),
            sqlx::Error::Database(db_err) if db_err.code().as_deref() == Some("23505") => {
                AppError::Conflict("Resource already exists".into())
            }
            _ => {
                tracing::error!("Database error: {error}");
                AppError::internal()
            }
        }
    }
}

impl From<std::io::Error> for AppError {
    fn from(error: std::io::Error) -> Self {
        tracing::error!("IO error: {error}");
        AppError::internal()
    }
}
