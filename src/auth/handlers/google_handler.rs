use axum::extract::State;
use std::sync::Arc;

use crate::app::AppState;
use crate::auth::{
    dtos::{GooglePhoneDto, GoogleSignInDto, LoginResponseDto, PhoneCodeDto, PhoneTokensDto},
    services::{GoogleService, PhoneCodes, SignInService},
    visitor::Visitor,
};
use crate::errors::app_error::AppError;
use crate::errors::extract::Json;
use crate::user::services::UserService;

const AGAIN: &str = "This sign-in didn't finish. Try again.";

/// Signs in with the token that Google gave the web app. `403` if it is nobody's here.
pub async fn google_sign_in(
    State(state): State<Arc<AppState>>,
    visitor: Visitor,
    Json(payload): Json<GoogleSignInDto>,
) -> Result<Json<LoginResponseDto>, AppError> {
    let who = GoogleService::verified(&state, &visitor, &payload.credential).await?;
    let user = GoogleService::account(&state, &who).await?;
    Ok(Json(SignInService::tokens(&state, &visitor, &user).await?))
}

/// The same in a phone's browser: gives a code that only the phone app can use.
pub async fn google_for_phone(
    State(state): State<Arc<AppState>>,
    visitor: Visitor,
    Json(payload): Json<GooglePhoneDto>,
) -> Result<Json<PhoneCodeDto>, AppError> {
    if !PhoneCodes::is_challenge(&payload.challenge) {
        return Err(AppError::BadRequest(AGAIN.into()));
    }
    let who = GoogleService::verified(&state, &visitor, &payload.credential).await?;
    let user = GoogleService::account(&state, &who).await?;
    let code = state.phone_codes.give(&user, &payload.challenge);
    Ok(Json(PhoneCodeDto { code }))
}

pub async fn phone_tokens(
    State(state): State<Arc<AppState>>,
    visitor: Visitor,
    Json(payload): Json<PhoneTokensDto>,
) -> Result<Json<LoginResponseDto>, AppError> {
    let limit = &state.attempts.sign_in;
    limit.hit_visitor(visitor.ip)?;
    let Some((id, session_version)) = state.phone_codes.take(&payload.code, &payload.verifier)
    else {
        return Err(SignInService::wrong(AGAIN).await);
    };
    limit.undo_visitor(visitor.ip);
    // The account may have a new password by now, or be deleted.
    let user = UserService::find_user_by_id(&state.db, id)
        .await
        .map_err(AppError::unavailable)?
        .filter(|user| user.session_version == session_version)
        .ok_or_else(|| AppError::BadRequest(AGAIN.into()))?;
    Ok(Json(SignInService::tokens(&state, &visitor, &user).await?))
}
