//! axum's extractors, with refusals in this app's own error body. Handlers use these instead of
//! axum's, which answer in plain text and can repeat what was sent.

use axum::{
    extract::{
        multipart::MultipartRejection,
        rejection::{PathRejection, QueryRejection},
        FromRequest, FromRequestParts, Request,
    },
    response::{IntoResponse, Response},
};
use mainstay::error::Error;
use serde::Serialize;

use super::app_error::AppError;

/// A JSON body, read by mainstay's `Json`.
#[derive(Debug, FromRequest)]
#[from_request(via(mainstay::json::Json), rejection(AppError))]
pub struct Json<T>(pub T);

impl<T: Serialize> IntoResponse for Json<T> {
    fn into_response(self) -> Response {
        axum::Json(self.0).into_response()
    }
}

#[derive(Debug, FromRequestParts)]
#[from_request(via(axum::extract::Path), rejection(AppError))]
pub struct Path<T>(pub T);

#[derive(Debug, FromRequestParts)]
#[from_request(via(axum::extract::Query), rejection(AppError))]
pub struct Query<T>(pub T);

/// An upload, sent as form data.
#[derive(Debug)]
pub struct Multipart(pub axum::extract::Multipart);

impl<S: Send + Sync> FromRequest<S> for Multipart {
    type Rejection = AppError;

    async fn from_request(req: Request, state: &S) -> Result<Self, AppError> {
        let form = axum::extract::Multipart::from_request(req, state).await?;
        Ok(Self(form))
    }
}

impl From<Error> for AppError {
    fn from(error: Error) -> Self {
        match error {
            Error::BadRequest(message) => AppError::BadRequest(message),
            Error::PayloadTooLarge(message) => AppError::PayloadTooLarge(message),
            Error::UnsupportedMediaType => AppError::UnsupportedMediaType,
            // The clients show one message, so the first problem is it.
            Error::Form(errors) => AppError::WrongForm(
                errors
                    .columns
                    .iter()
                    .flat_map(|(field, wrong)| wrong.iter().map(move |w| format!("{field} {w}")))
                    .chain(errors.others)
                    .next()
                    .unwrap_or_else(|| "The request has the wrong form".into()),
            ),
            // Reading JSON gives no others.
            other => {
                tracing::error!("Unexpected error: {other}");
                AppError::internal()
            }
        }
    }
}

impl From<PathRejection> for AppError {
    fn from(rejection: PathRejection) -> Self {
        if rejection.status().is_server_error() {
            tracing::error!("A route doesn't match its handler: {rejection}");
            return AppError::internal();
        }
        AppError::BadRequest("The address isn't valid".into())
    }
}

impl From<QueryRejection> for AppError {
    fn from(_: QueryRejection) -> Self {
        AppError::BadRequest("The address isn't valid".into())
    }
}

impl From<MultipartRejection> for AppError {
    fn from(_: MultipartRejection) -> Self {
        AppError::BadRequest("The upload isn't valid form data".into())
    }
}
