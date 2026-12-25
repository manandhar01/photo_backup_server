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
    /// Too many attempts; try again after this long.
    TooManyRequests(std::time::Duration),
    /// The database can't be reached: nothing is wrong with the request, try again later.
    ServiceUnavailable(String),
    InternalServerError(String),
    EndOfFile,
}

impl AppError {
    pub fn internal() -> Self {
        AppError::InternalServerError("Something went wrong".into())
    }

    /// For a failed query where any other answer would be read as "signed out".
    pub fn unavailable(error: sqlx::Error) -> Self {
        tracing::error!("Database error: {error}");
        AppError::ServiceUnavailable("The server can't reach its database. Try again later".into())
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

        if let AppError::TooManyRequests(wait) = self {
            let seconds = wait.as_secs().max(1);
            let mut response = ErrorResponseDto::from(self).into_response();
            response
                .headers_mut()
                .insert(axum::http::header::RETRY_AFTER, seconds.into());
            return response;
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
