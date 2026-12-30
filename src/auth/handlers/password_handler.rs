use axum::{extract::State, http::StatusCode};
use std::sync::Arc;

use crate::app::AppState;
use crate::auth::{
    dtos::{
        EmailCodeDto, ForgotPasswordDto, GoogleWayDto, LoginResponseDto, ResetPasswordDto,
        ResetTokenDto, WaysDto,
    },
    services::{CodeService, ResetService, SignInService},
    visitor::Visitor,
};
use crate::email::{self, Reason};
use crate::errors::app_error::AppError;
use crate::errors::extract::Json;

/// What a client may offer. An older server answers 404: then only email and password.
pub async fn ways(State(state): State<Arc<AppState>>) -> Json<WaysDto> {
    Json(WaysDto {
        email: state.email.is_set_up(),
        google: state.google.as_ref().map(|google| GoogleWayDto {
            client_id: google.client_id().into(),
            web_app: state.web_app.clone(),
        }),
    })
}

/// Always the same answer, and at once: the work comes after it, so that neither the answer nor
/// its time says whether the address has an account.
pub async fn forgot_password(
    State(state): State<Arc<AppState>>,
    visitor: Visitor,
    Json(payload): Json<ForgotPasswordDto>,
) -> Result<StatusCode, AppError> {
    CodeService::ensure_email(&state)?;
    let email = email::normalize(&payload.email)?;
    state.attempts.codes.hit_visitor(visitor.ip)?;
    let changes = state.changes.clone();
    changes.spawn(async move { ResetService::send_code(&state, &email).await });
    Ok(StatusCode::NO_CONTENT)
}

/// Takes the code. By itself this changes nothing and signs nobody in.
pub async fn reset_code(
    State(state): State<Arc<AppState>>,
    visitor: Visitor,
    Json(payload): Json<EmailCodeDto>,
) -> Result<Json<ResetTokenDto>, AppError> {
    let email = email::normalize(&payload.email)?;
    let id = ResetService::account(&state.db, &email)
        .await
        .map_err(AppError::unavailable)?;
    // Also without an account, so that it takes as long.
    let whose = CodeService::of(id, &email, Reason::Reset);
    CodeService::check(&state, &visitor, &whose, &payload.code).await?;
    let id = id.ok_or_else(AppError::internal)?;
    let token = ResetService::token(&state.db, id, &email).await?;
    Ok(Json(ResetTokenDto { token }))
}

/// Sets the new password, ends every sign-in and starts a new one.
pub async fn reset_password(
    State(state): State<Arc<AppState>>,
    visitor: Visitor,
    Json(payload): Json<ResetPasswordDto>,
) -> Result<Json<LoginResponseDto>, AppError> {
    let user = ResetService::set(&state, &payload.token, &payload.password).await?;
    tracing::info!("New password with a code: user_id={}", user.id);
    Ok(Json(SignInService::tokens(&state, &visitor, &user).await?))
}
