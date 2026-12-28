use axum::response::{IntoResponse, Response};

use mainstay::cause;

use crate::errors::error_response_dto::ErrorResponseDto;

#[derive(Debug, Clone)]
pub enum AppError {
    BadRequest(String),
    Unauthorized(String),
    /// Signed in, but not allowed (e.g. admin only).
    Forbidden(String),
    NotFound(String),
    /// The address exists, but not for this method.
    MethodNotAllowed,
    Conflict(String),
    PayloadTooLarge(String),
    /// A JSON body sent as something else.
    UnsupportedMediaType,
    /// A JSON body with a missing or wrong field.
    WrongForm(String),
    RangeNotSatisfiable(u64),
    /// The server is too low on disk space to accept more data.
    InsufficientStorage(String),
    /// The client stopped sending its request.
    RequestTimeout,
    /// Too many attempts; try again after this long.
    TooManyRequests(std::time::Duration),
    /// The database can't be reached: nothing is wrong with the request, try again later.
    ServiceUnavailable(String),
    /// With a fixed text: it goes to the log.
    InternalServerError(&'static str),
    EndOfFile,
}

impl AppError {
    pub fn internal() -> Self {
        AppError::InternalServerError("Something went wrong")
    }

    /// For the log: which kind it is. The other texts are left out, since they are for the client
    /// and can hold what it sent.
    pub fn for_log(&self) -> String {
        let code = ErrorResponseDto::from(self.clone()).code;
        match self {
            AppError::InternalServerError(what) => format!("{code}: {what}"),
            _ => code.into(),
        }
    }

    /// For a failed query where any other answer would be read as "signed out".
    pub fn unavailable(error: sqlx::Error) -> Self {
        tracing::error!("A query failed: {}", cause::of_database(&error));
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
            // Rounded up: a client that comes back early is refused again.
            let seconds = wait.as_millis().div_ceil(1000).max(1) as u64;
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
                tracing::error!("A query failed: {}", cause::of_database(&error));
                AppError::internal()
            }
        }
    }
}

impl From<std::io::Error> for AppError {
    fn from(error: std::io::Error) -> Self {
        tracing::error!("Reading or writing failed: {}", cause::of(&error.into()));
        AppError::internal()
    }
}
