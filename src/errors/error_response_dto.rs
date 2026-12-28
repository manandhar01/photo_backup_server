use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Serialize;

use super::app_error::AppError;

/// The body of every error answer. Installed phone apps read `message` and `status`.
#[derive(Debug, Serialize)]
pub struct ErrorResponseDto {
    pub message: String,
    pub status: u16,
    /// What went wrong, for programs. The names are mainstay's where it has one.
    pub code: &'static str,
}

impl IntoResponse for ErrorResponseDto {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, Json(self)).into_response()
    }
}

impl From<AppError> for ErrorResponseDto {
    fn from(error: AppError) -> Self {
        let (status, code, message) = match error {
            AppError::BadRequest(m) => (StatusCode::BAD_REQUEST, "BAD_REQUEST", m),
            AppError::Unauthorized(m) => (StatusCode::UNAUTHORIZED, "UNAUTHORIZED", m),
            AppError::Forbidden(m) => (StatusCode::FORBIDDEN, "FORBIDDEN", m),
            AppError::NotFound(m) => (StatusCode::NOT_FOUND, "NOT_FOUND", m),
            AppError::MethodNotAllowed => (
                StatusCode::METHOD_NOT_ALLOWED,
                "METHOD_NOT_ALLOWED",
                "Method not allowed".into(),
            ),
            AppError::Conflict(m) => (StatusCode::CONFLICT, "CONFLICT", m),
            AppError::PayloadTooLarge(m) => (StatusCode::PAYLOAD_TOO_LARGE, "PAYLOAD_TOO_LARGE", m),
            AppError::UnsupportedMediaType => (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "UNSUPPORTED_MEDIA_TYPE",
                "Send the request with Content-Type: application/json".into(),
            ),
            AppError::RangeNotSatisfiable(size) => (
                StatusCode::RANGE_NOT_SATISFIABLE,
                "RANGE_NOT_SATISFIABLE",
                format!("Range not satisfiable for size {size}"),
            ),
            AppError::WrongForm(m) => (StatusCode::UNPROCESSABLE_ENTITY, "FORM_ERROR", m),
            AppError::InsufficientStorage(m) => {
                (StatusCode::INSUFFICIENT_STORAGE, "INSUFFICIENT_STORAGE", m)
            }
            AppError::RequestTimeout => (
                StatusCode::REQUEST_TIMEOUT,
                "REQUEST_TIMEOUT",
                "The request took too long to arrive".into(),
            ),
            AppError::TooManyRequests(wait) => {
                let wait = match wait.as_secs().div_ceil(60) {
                    0 | 1 => "1 minute".to_string(),
                    minutes => format!("{minutes} minutes"),
                };
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    "TOO_MANY_REQUESTS",
                    format!("Too many attempts. Try again in {wait}"),
                )
            }
            AppError::ServiceUnavailable(m) => {
                (StatusCode::SERVICE_UNAVAILABLE, "SERVICE_UNAVAILABLE", m)
            }
            AppError::InternalServerError(m) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                m.into(),
            ),
            AppError::EndOfFile => (StatusCode::NO_CONTENT, "NO_CONTENT", String::new()),
        };
        Self {
            message,
            status: status.as_u16(),
            code,
        }
    }
}
