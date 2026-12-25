use axum::{
    response::{IntoResponse, Response},
    Json,
};
use hyper::StatusCode;
use serde::Serialize;

use super::app_error::AppError;

#[derive(Debug, Serialize)]
pub struct ErrorResponseDto {
    pub message: String,
    pub status: u16,
}

impl ErrorResponseDto {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status: status.as_u16(),
            message: message.into(),
        }
    }
}

impl IntoResponse for ErrorResponseDto {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let body = Json(&self);

        (status, body).into_response()
    }
}

impl From<AppError> for ErrorResponseDto {
    fn from(error: AppError) -> Self {
        match error {
            AppError::BadRequest(message) => {
                ErrorResponseDto::new(StatusCode::BAD_REQUEST, message)
            }
            AppError::Unauthorized(message) => {
                ErrorResponseDto::new(StatusCode::UNAUTHORIZED, message)
            }
            AppError::Forbidden(message) => ErrorResponseDto::new(StatusCode::FORBIDDEN, message),
            AppError::NotFound(message) => ErrorResponseDto::new(StatusCode::NOT_FOUND, message),
            AppError::Conflict(message) => ErrorResponseDto::new(StatusCode::CONFLICT, message),
            AppError::PayloadTooLarge(message) => {
                ErrorResponseDto::new(StatusCode::PAYLOAD_TOO_LARGE, message)
            }
            AppError::RangeNotSatisfiable(size) => ErrorResponseDto::new(
                StatusCode::RANGE_NOT_SATISFIABLE,
                format!("Range not satisfiable for size {size}"),
            ),
            AppError::InsufficientStorage(message) => {
                ErrorResponseDto::new(StatusCode::INSUFFICIENT_STORAGE, message)
            }
            AppError::TooManyRequests(wait) => {
                let wait = match wait.as_secs().div_ceil(60) {
                    0 | 1 => "1 minute".to_string(),
                    minutes => format!("{minutes} minutes"),
                };
                ErrorResponseDto::new(
                    StatusCode::TOO_MANY_REQUESTS,
                    format!("Too many attempts. Try again in {wait}"),
                )
            }
            AppError::ServiceUnavailable(message) => {
                ErrorResponseDto::new(StatusCode::SERVICE_UNAVAILABLE, message)
            }
            AppError::InternalServerError(message) => {
                ErrorResponseDto::new(StatusCode::INTERNAL_SERVER_ERROR, message)
            }
            AppError::EndOfFile => ErrorResponseDto::new(StatusCode::NO_CONTENT, "".to_string()),
        }
    }
}
